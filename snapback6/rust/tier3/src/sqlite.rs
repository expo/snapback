//! SQLite Tier-3 multi-partition server (`LLP 5000` §9, `LLP 5000.006`, `LLP 5000.007 D1–D3`).
//!
//! Held byte-for-byte to [`crate::reference::ReferenceTier3Server`] over canonical binary
//! encoding (`snapback6_wire::tier3_wire::encode_tier3_reply`), while delivering:
//! - `PRAGMA synchronous = FULL` + group-commit `IMMEDIATE` transactions (`t3_commit_batches`
//!   + transactional `t3_logical_log` pruned strictly at `position <= D`).
//! - Immutable position-tagged `Arc<StampsSnapshot>` published after every commit so
//!   read-only `/v1/sync` replies and `/v1/hint` brokers run off the writer thread with zero
//!   `P7` tear and `<= 0.1 ms` idle latency over 801 partitions (`<= 22` statements/decision).
//! - Stateless `(collection, row_key)` keyset transfers with frozen finite `catchup_end_pos`
//!   reconstructed identically from `t3_change_history`.
//! - Disjoint `AccountRoots`, maintained root fields, `O(1)` `DeleteRoot`, `RowOp`,
//!   `ConditionalBackfill`, and `attached_version` server-stored attached sets.
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000#9-speed — in-memory partition/unit stamps for <=0.1ms idle reply over 801 partitions and <=22 statements/decision
// @ref LLP 5000.007#d2-writer-actor-group-commit-crash-idempotent-commit-group-archive--restore-reconciliation — transactional logical log + commit-group spans under synchronous=FULL
// @ref LLP 5000.007#d3-atomic-single-wal-snapshot-replies-off-writer-through-aware--4-kib-hints-presence--http-client — immutable position-tagged StampsSnapshot + off-writer WAL snapshot replies
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use snapback6_schema::releases::{
    ServerIndexSpec, enforce_declared_bounds, enforce_declared_bounds_on_row,
};
use snapback6_wire::row::{FieldValue, Operation, Row};
use snapback6_wire::rules::{
    CallerPolicy, OpEvalContext, OpEvalOutcome, OpRole, OpSlotLookup, OpSnapshot, eval_closed_form,
};
use snapback6_wire::tier3_wire::ResolvedRowWrite;
use snapback6_wire::{Chain, Installation, Salt, genesis_chain, hex_encode, next_chain, reason};

use crate::types::{
    DirectoryDelta, DurabilityModeFlag, PartitionId, Role, RowDelta, SnapshotMembership,
    SnapshotPartitionMeta, StagedPage, StampsSnapshot, Tier3Action, Tier3Outcome, Tier3Refusal,
    Tier3Schema, Tier3SyncReply, Tier3SyncRequest, Tier3SyncResponse, TransferCursor,
    TransferPhase, UnitDelta, UnitId, attached_units_digest,
};

type WriteOutcomeMeta = (Vec<UnitId>, Vec<(u32, i64)>);
type LatestChangeMap = BTreeMap<(String, String), (u64, Option<Vec<u8>>)>;

#[derive(Clone, Debug)]
struct CachedInstallation {
    account_id: String,
    frontier: u64,
    chain: Chain,
    verdicts: BTreeMap<u64, Tier3Outcome>,
    attached_version: u64,
    attached_set: BTreeSet<UnitId>,
    attached_digest: snapback6_wire::Digest32,
    prev_attached_version: Option<u64>,
    prev_attached_set: BTreeSet<UnitId>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct VerdictMetaJson {
    #[serde(default)]
    app_reason: u16,
    #[serde(default)]
    written_units: Vec<UnitId>,
    #[serde(default)]
    server_stamps: Vec<(u32, i64)>,
    #[serde(default)]
    resolved_writes: Vec<ResolvedRowWrite>,
}

fn encode_verdict_meta(
    app_reason: u16,
    written_units: &[UnitId],
    server_stamps: &[(u32, i64)],
    resolved_writes: &[ResolvedRowWrite],
) -> String {
    serde_json::to_string(&VerdictMetaJson {
        app_reason,
        written_units: written_units.to_vec(),
        server_stamps: server_stamps.to_vec(),
        resolved_writes: resolved_writes.to_vec(),
    })
    .unwrap_or_else(|_| "{}".into())
}

fn decode_verdict_meta(json: &str) -> VerdictMetaJson {
    if let Ok(m) = serde_json::from_str::<VerdictMetaJson>(json) {
        return m;
    }
    let (written_units, server_stamps): (Vec<UnitId>, Vec<(u32, i64)>) =
        serde_json::from_str(json).unwrap_or_default();
    VerdictMetaJson {
        app_reason: 0,
        written_units,
        server_stamps,
        resolved_writes: Vec::new(),
    }
}

struct SqlDecision {
    accepted: bool,
    reason: u8,
    app_reason: u16,
    written_units: Vec<UnitId>,
    server_stamps: Vec<(u32, i64)>,
    resolved_writes: Vec<ResolvedRowWrite>,
    touched_partitions: Vec<PartitionId>,
}

impl SqlDecision {
    fn refused(reason: u8, app_reason: u16) -> Self {
        Self {
            accepted: false,
            reason,
            app_reason,
            written_units: Vec::new(),
            server_stamps: Vec::new(),
            resolved_writes: Vec::new(),
            touched_partitions: Vec::new(),
        }
    }

    fn accepted(
        written_units: Vec<UnitId>,
        server_stamps: Vec<(u32, i64)>,
        resolved_writes: Vec<ResolvedRowWrite>,
        touched_partitions: Vec<PartitionId>,
    ) -> Self {
        Self {
            accepted: true,
            reason: 0,
            app_reason: 0,
            written_units,
            server_stamps,
            resolved_writes,
            touched_partitions,
        }
    }
}

struct SqlOpSnapshot<'a> {
    srv: &'a Tier3SqlServer,
    actor: &'a str,
    now_ms: i64,
    partitions: &'a [PartitionId],
}

impl OpSnapshot for SqlOpSnapshot<'_> {
    fn read_row(
        &self,
        partition_idx: u8,
        collection: &str,
        key: &str,
        _optimistic_fresh: bool,
    ) -> OpSlotLookup {
        let Some(p) = self.partitions.get(partition_idx as usize) else {
            return OpSlotLookup::Held(None);
        };
        let pk = p.canonical_key();
        let bytes: Option<Vec<u8>> = self
            .srv
            .conn
            .query_row(
                "SELECT value FROM t3_rows WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                params![pk, collection, key],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        OpSlotLookup::Held(bytes.and_then(|b| Row::decode(&b).ok()))
    }

    fn read_root(&self, partition_idx: u8) -> Option<(String, String, OpSlotLookup)> {
        let PartitionId::Root { group, root_id } = self.partitions.get(partition_idx as usize)? else {
            return None;
        };
        let pk = PartitionId::Root {
            group: group.clone(),
            root_id: root_id.clone(),
        }
        .canonical_key();
        let bytes: Option<Vec<u8>> = self
            .srv
            .conn
            .query_row(
                "SELECT value FROM t3_rows WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                params![pk, group, root_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        Some((
            group.clone(),
            root_id.clone(),
            OpSlotLookup::Held(bytes.and_then(|b| Row::decode(&b).ok())),
        ))
    }

    fn read_parent_root(&self, partition_idx: u8) -> OpSlotLookup {
        let Some(p) = self.partitions.get(partition_idx as usize) else {
            return OpSlotLookup::Held(None);
        };
        let Some(parent) = self.srv.partitions.get(p).and_then(|m| m.parent.as_ref()) else {
            return OpSlotLookup::Held(None);
        };
        // Strict `LLP 5000 §8.4` disclosure gate: direct child guests who cannot read parent
        // NEVER observe parent root fields!
        if self.actor != "__snapback_service__" && !self.srv.can_read(self.actor, parent, self.now_ms)
        {
            return OpSlotLookup::Held(None);
        }
        let PartitionId::Root { group, root_id } = parent else {
            return OpSlotLookup::Held(None);
        };
        let pk = parent.canonical_key();
        let bytes: Option<Vec<u8>> = self
            .srv
            .conn
            .query_row(
                "SELECT value FROM t3_rows WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                params![pk, group, root_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        OpSlotLookup::Held(bytes.and_then(|b| Row::decode(&b).ok()))
    }
}

/// Effect-logged outcome recorded on `CallOp` logical log envelopes (`LLP 5000.008 D4`) so
/// disaster restores apply committed rule transitions verbatim without re-executing later
/// Tier-1 rule edits (`P13`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecidedLogEffects {
    pub accepted: bool,
    pub reason: u8,
    pub app_reason: u16,
    pub written_units: Vec<UnitId>,
    pub server_stamps: Vec<(u32, i64)>,
    pub resolved_writes: Vec<ResolvedRowWrite>,
}

/// Compact deterministic logical-log record stored inside `t3_logical_log` and shipped
/// inside commit-group archive objects (`LLP 5000.007 D2.2, D2.4`, `LLP 5000.008 D4`) so
/// disaster restores replay rows AND preserve installation frontiers, chains, and verdicts cleanly!
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3LogEnvelope {
    pub origin_incarnation: u64,
    pub position: u64,
    pub actor: String,
    pub installation: Installation,
    pub action_number: u64,
    pub salt: Salt,
    pub now_ms: i64,
    pub action_bytes: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_effects: Option<DecidedLogEffects>,
}

/// One durable commit-group batch queued for the off-writer archive shipper
/// (`LLP 5000.007 D2.1–D2.2`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitGroupLogBatch {
    pub batch_start: u64,
    pub batch_end: u64,
    pub records: Vec<(u64, bool, Vec<u8>)>,
}

pub struct Tier3SqlServer {
    conn: Connection,
    schema: Tier3Schema,
    incarnation: u64,
    position: u64,
    durable_position: u64,
    monotonic_clock_ms: i64,
    durability_mode: DurabilityModeFlag,
    /// Mutable live mirrors (snapshotted into `Arc<StampsSnapshot>` after every commit).
    unit_stamp: HashMap<UnitId, u64>,
    account_dir_stamp: HashMap<String, u64>,
    partition_auth_stamp: HashMap<PartitionId, u64>,
    root_stamp: HashMap<PartitionId, u64>,
    partitions: HashMap<PartitionId, SnapshotPartitionMeta>,
    through_children: HashMap<PartitionId, BTreeSet<PartitionId>>,
    memberships_by_account: HashMap<String, HashMap<PartitionId, SnapshotMembership>>,
    members_by_partition: HashMap<PartitionId, BTreeMap<String, SnapshotMembership>>,
    active_segments: HashMap<(PartitionId, String), u32>,
    segment_stats: HashMap<(PartitionId, String, u32), (usize, usize)>,
    installations: HashMap<Installation, CachedInstallation>,
    /// Published immutable snapshot ring (last 64 commits) for off-writer WAL readers (`D3.1`).
    published_snapshot: Arc<StampsSnapshot>,
    snapshot_ring: VecDeque<Arc<StampsSnapshot>>,
    /// Touched partitions on the most recent commit (for off-writer hint broker wakeups).
    last_touched_partitions: Vec<PartitionId>,
    /// Instrumentation counters for `LLP 5000` §9 verification.
    last_decision_statements: usize,
    last_reply_sql_queries: usize,
}

impl Tier3SqlServer {
    pub fn open(
        sqlite_path: &Path,
        schema: Tier3Schema,
        incarnation: u64,
        sync_durable: bool,
    ) -> Result<Self, String> {
        let mode = if sync_durable {
            DurabilityModeFlag::SyncArchive
        } else {
            DurabilityModeFlag::AsyncArchive
        };
        Self::open_with_mode(sqlite_path, schema, incarnation, mode)
    }

    pub fn open_with_mode(
        sqlite_path: &Path,
        schema: Tier3Schema,
        incarnation: u64,
        durability_mode: DurabilityModeFlag,
    ) -> Result<Self, String> {
        if let Some(parent) = sqlite_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let conn = Connection::open(sqlite_path).map_err(|e| e.to_string())?;
        Self::init_conn(conn, schema, incarnation, durability_mode)
    }

    pub fn open_in_memory(
        schema: Tier3Schema,
        incarnation: u64,
        sync_durable: bool,
    ) -> Result<Self, String> {
        let mode = if sync_durable {
            DurabilityModeFlag::SyncArchive
        } else {
            DurabilityModeFlag::AsyncArchive
        };
        let conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
        Self::init_conn(conn, schema, incarnation, mode)
    }

    fn init_conn(
        conn: Connection,
        schema: Tier3Schema,
        incarnation: u64,
        durability_mode: DurabilityModeFlag,
    ) -> Result<Self, String> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS t3_meta (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 incarnation INTEGER NOT NULL,
                 position INTEGER NOT NULL,
                 durable_position INTEGER NOT NULL,
                 monotonic_clock_ms INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS t3_partitions (
                 partition_key TEXT PRIMARY KEY,
                 group_name TEXT,
                 parent_key TEXT,
                 deleted_at_pos INTEGER,
                 order_key INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS t3_memberships (
                 partition_key TEXT NOT NULL,
                 account_id TEXT NOT NULL,
                 role INTEGER NOT NULL,
                 expires_at INTEGER,
                 granted_pos INTEGER NOT NULL,
                 PRIMARY KEY (partition_key, account_id)
             );
             CREATE TABLE IF NOT EXISTS t3_dir_log (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 dir_pos INTEGER NOT NULL,
                 account_id TEXT NOT NULL,
                 payload TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_t3_dir_acct_pos
                 ON t3_dir_log (account_id, dir_pos);
             CREATE TABLE IF NOT EXISTS t3_rows (
                 partition_key TEXT NOT NULL,
                 collection TEXT NOT NULL,
                 row_key TEXT NOT NULL,
                 value BLOB NOT NULL,
                 updated_pos INTEGER NOT NULL,
                 segment_index INTEGER NOT NULL DEFAULT -1,
                 is_root INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (partition_key, collection, row_key)
             );
             CREATE INDEX IF NOT EXISTS idx_t3_rows_unit_pos
                 ON t3_rows (partition_key, is_root, segment_index, updated_pos);
             CREATE TABLE IF NOT EXISTS t3_gone (
                 partition_key TEXT NOT NULL,
                 collection TEXT NOT NULL,
                 row_key TEXT NOT NULL,
                 gone_pos INTEGER NOT NULL,
                 segment_index INTEGER NOT NULL DEFAULT -1,
                 is_root INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (partition_key, collection, row_key)
             );
             CREATE INDEX IF NOT EXISTS idx_t3_gone_unit_pos
                 ON t3_gone (partition_key, is_root, segment_index, gone_pos);
             CREATE TABLE IF NOT EXISTS t3_change_history (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 pos INTEGER NOT NULL,
                 partition_key TEXT NOT NULL,
                 collection TEXT NOT NULL,
                 row_key TEXT NOT NULL,
                 segment_index INTEGER NOT NULL DEFAULT -1,
                 is_root INTEGER NOT NULL DEFAULT 0,
                 value BLOB
             );
             CREATE INDEX IF NOT EXISTS idx_t3_hist_unit_pos
                 ON t3_change_history (partition_key, is_root, segment_index, pos);
             CREATE TABLE IF NOT EXISTS t3_installations (
                 installation_hex TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 frontier INTEGER NOT NULL,
                 chain BLOB NOT NULL,
                 attached_version INTEGER NOT NULL DEFAULT 0,
                 attached_set_json TEXT NOT NULL DEFAULT '[]'
             );
             CREATE TABLE IF NOT EXISTS t3_verdicts (
                 installation_hex TEXT NOT NULL,
                 number INTEGER NOT NULL,
                 accepted INTEGER NOT NULL,
                 reason INTEGER NOT NULL,
                 position INTEGER NOT NULL,
                 chain BLOB NOT NULL,
                 meta_json TEXT NOT NULL DEFAULT '[[],[]]',
                 PRIMARY KEY (installation_hex, number)
             );
             CREATE TABLE IF NOT EXISTS t3_logical_log (
                 position INTEGER PRIMARY KEY,
                 is_erasure INTEGER NOT NULL,
                 payload BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS t3_commit_batches (
                 batch_start INTEGER PRIMARY KEY,
                 batch_end INTEGER NOT NULL
             );",
        )
        .map_err(|e| e.to_string())?;

        // Migration safety for existing databases created prior to `monotonic_clock_ms`.
        let _ = conn.execute(
            "ALTER TABLE t3_meta ADD COLUMN monotonic_clock_ms INTEGER NOT NULL DEFAULT 0",
            [],
        );

        let existing: Option<(u64, u64, u64, i64)> = conn
            .query_row(
                "SELECT incarnation, position, durable_position, monotonic_clock_ms FROM t3_meta WHERE id = 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? as u64,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, i64>(2)? as u64,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;

        let (inc, pos, dur, mono_clk) = match existing {
            Some(row) => row,
            None => {
                conn.execute(
                    "INSERT INTO t3_meta (id, incarnation, position, durable_position, monotonic_clock_ms) VALUES (1, ?1, 0, 0, 0)",
                    params![incarnation as i64],
                )
                .map_err(|e| e.to_string())?;
                conn.execute(
                    "INSERT OR IGNORE INTO t3_partitions (partition_key, group_name, parent_key, deleted_at_pos, order_key)
                     VALUES ('everyone', NULL, NULL, NULL, 0)",
                    [],
                )
                .map_err(|e| e.to_string())?;
                (incarnation, 0, 0, 0)
            }
        };

        let mut srv = Self {
            conn,
            schema,
            incarnation: inc,
            position: pos,
            durable_position: dur,
            monotonic_clock_ms: mono_clk,
            durability_mode,
            unit_stamp: HashMap::new(),
            account_dir_stamp: HashMap::new(),
            partition_auth_stamp: HashMap::new(),
            root_stamp: HashMap::new(),
            partitions: HashMap::new(),
            through_children: HashMap::new(),
            memberships_by_account: HashMap::new(),
            members_by_partition: HashMap::new(),
            active_segments: HashMap::new(),
            segment_stats: HashMap::new(),
            installations: HashMap::new(),
            published_snapshot: Arc::new(StampsSnapshot::default()),
            snapshot_ring: VecDeque::new(),
            last_touched_partitions: Vec::new(),
            last_decision_statements: 0,
            last_reply_sql_queries: 0,
        };
        srv.rebuild_in_memory_caches()?;
        srv.publish_snapshot();
        Ok(srv)
    }

    fn rebuild_in_memory_caches(&mut self) -> Result<(), String> {
        {
            let mut stmt = self
                .conn
                .prepare("SELECT partition_key, parent_key, deleted_at_pos, order_key FROM t3_partitions")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (pk, parent_k, del, order_key) = r.map_err(|e| e.to_string())?;
                let pid = PartitionId::parse_canonical(&pk)?;
                let parent = parent_k
                    .as_deref()
                    .map(PartitionId::parse_canonical)
                    .transpose()?;
                if let Some(ref pp) = parent {
                    self.through_children
                        .entry(pp.clone())
                        .or_default()
                        .insert(pid.clone());
                }
                if let Some(dp) = del {
                    let dp = dp as u64;
                    self.partition_auth_stamp.insert(pid.clone(), dp);
                    self.root_stamp.insert(pid.clone(), dp);
                }
                self.partitions.insert(
                    pid,
                    SnapshotPartitionMeta {
                        parent,
                        deleted_at_pos: del.map(|v| v as u64),
                        order_key,
                    },
                );
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("SELECT partition_key, account_id, role, expires_at, granted_pos FROM t3_memberships")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, i64>(4)? as u64,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (pk, acct, role_i, exp, gpos) = r.map_err(|e| e.to_string())?;
                let pid = PartitionId::parse_canonical(&pk)?;
                let role = if role_i == 0 { Role::Owner } else { Role::Member };
                let cm = SnapshotMembership {
                    role,
                    expires_at: exp,
                };
                self.memberships_by_account
                    .entry(acct.clone())
                    .or_default()
                    .insert(pid.clone(), cm);
                self.members_by_partition
                    .entry(pid.clone())
                    .or_default()
                    .insert(acct, cm);
                let e = self.partition_auth_stamp.entry(pid).or_insert(0);
                *e = (*e).max(gpos);
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("SELECT account_id, MAX(dir_pos) FROM t3_dir_log GROUP BY account_id")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (acct, max_pos) = r.map_err(|e| e.to_string())?;
                self.account_dir_stamp.insert(acct, max_pos);
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT partition_key, collection, segment_index, is_root, COUNT(*), COALESCE(SUM(LENGTH(value) + LENGTH(row_key) + LENGTH(collection) + 32), 0), MAX(updated_pos)
                     FROM t3_rows
                     GROUP BY partition_key, collection, segment_index, is_root",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get::<_, i64>(4)? as usize,
                        r.get::<_, i64>(5)? as usize,
                        r.get::<_, i64>(6)? as u64,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (pk, coll, seg, is_root, cnt, bytes, max_pos) = r.map_err(|e| e.to_string())?;
                let pid = PartitionId::parse_canonical(&pk)?;
                let unit = if is_root {
                    let rs = self.root_stamp.entry(pid).or_insert(0);
                    *rs = (*rs).max(max_pos);
                    UnitId::AccountRoots
                } else if seg < 0 {
                    UnitId::PartitionEager(pid)
                } else {
                    let s = seg as u32;
                    let tail = self
                        .active_segments
                        .entry((pid.clone(), coll.clone()))
                        .or_insert(0);
                    *tail = (*tail).max(s);
                    self.segment_stats
                        .insert((pid.clone(), coll.clone(), s), (cnt, bytes));
                    UnitId::Segment {
                        partition: pid,
                        collection: coll,
                        segment_index: s,
                    }
                };
                let entry = self.unit_stamp.entry(unit).or_insert(0);
                *entry = (*entry).max(max_pos);
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT partition_key, collection, segment_index, is_root, MAX(gone_pos)
                     FROM t3_gone
                     GROUP BY partition_key, collection, segment_index, is_root",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get::<_, i64>(4)? as u64,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (pk, coll, seg, is_root, max_pos) = r.map_err(|e| e.to_string())?;
                let pid = PartitionId::parse_canonical(&pk)?;
                let unit = if is_root {
                    UnitId::AccountRoots
                } else if seg < 0 {
                    UnitId::PartitionEager(pid)
                } else {
                    UnitId::Segment {
                        partition: pid,
                        collection: coll,
                        segment_index: seg as u32,
                    }
                };
                let entry = self.unit_stamp.entry(unit).or_insert(0);
                *entry = (*entry).max(max_pos);
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("SELECT installation_hex, account_id, frontier, chain, attached_version, attached_set_json FROM t3_installations")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)? as u64,
                        r.get::<_, Vec<u8>>(3)?,
                        r.get::<_, i64>(4)? as u64,
                        r.get::<_, String>(5)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (ihex, acct, frontier, chain_b, attached_version, attached_json) =
                    r.map_err(|e| e.to_string())?;
                let inst_b = snapback6_wire::hex_decode(&ihex)
                    .ok_or_else(|| "invalid installation hex".to_string())?;
                let inst: Installation = inst_b
                    .as_slice()
                    .try_into()
                    .map_err(|_| "bad installation len")?;
                let chain: Chain = chain_b
                    .as_slice()
                    .try_into()
                    .map_err(|_| "bad chain len")?;
                let attached_vec: Vec<UnitId> =
                    serde_json::from_str(&attached_json).unwrap_or_default();
                let attached_digest = attached_units_digest(&attached_vec);
                let attached_set: BTreeSet<UnitId> = attached_vec.into_iter().collect();
                let mut verdicts = BTreeMap::new();
                let mut vstmt = self
                    .conn
                    .prepare(
                        "SELECT number, accepted, reason, position, chain, meta_json FROM t3_verdicts
                         WHERE installation_hex = ?1 ORDER BY number ASC",
                    )
                    .map_err(|e| e.to_string())?;
                let vrows = vstmt
                    .query_map(params![ihex], |vr| {
                        Ok((
                            vr.get::<_, i64>(0)? as u64,
                            vr.get::<_, i64>(1)? != 0,
                            vr.get::<_, i64>(2)? as u8,
                            vr.get::<_, i64>(3)? as u64,
                            vr.get::<_, Vec<u8>>(4)?,
                            vr.get::<_, String>(5)?,
                        ))
                    })
                    .map_err(|e| e.to_string())?;
                for vr in vrows {
                    let (number, accepted, reason_code, position, cb, meta_json) =
                        vr.map_err(|e| e.to_string())?;
                    let c: Chain = cb.as_slice().try_into().map_err(|_| "bad verdict chain")?;
                    let meta = decode_verdict_meta(&meta_json);
                    verdicts.insert(
                        number,
                        Tier3Outcome {
                            number,
                            accepted,
                            reason: reason_code,
                            app_reason: meta.app_reason,
                            position,
                            chain: c,
                            written_units: meta.written_units,
                            server_stamps: meta.server_stamps,
                            resolved_writes: meta.resolved_writes,
                        },
                    );
                }
                self.installations.insert(
                    inst,
                    CachedInstallation {
                        account_id: acct,
                        frontier,
                        chain,
                        verdicts,
                        attached_version,
                        attached_set,
                        attached_digest,
                        prev_attached_version: None,
                        prev_attached_set: BTreeSet::new(),
                    },
                );
            }
        }
        Ok(())
    }

    fn publish_snapshot(&mut self) {
        let snap = Arc::new(StampsSnapshot {
            incarnation: self.incarnation,
            position: self.position,
            durable_position: self.durable_position(),
            durability_mode: self.durability_mode,
            unit_stamp: self.unit_stamp.clone(),
            account_dir_stamp: self.account_dir_stamp.clone(),
            partition_auth_stamp: self.partition_auth_stamp.clone(),
            root_stamp: self.root_stamp.clone(),
            partitions: self.partitions.clone(),
            through_children: self.through_children.clone(),
            memberships_by_account: self.memberships_by_account.clone(),
            members_by_partition: self.members_by_partition.clone(),
            active_segments: self.active_segments.clone(),
        });
        self.published_snapshot = Arc::clone(&snap);
        self.snapshot_ring.push_back(snap);
        while self.snapshot_ring.len() > 64 {
            self.snapshot_ring.pop_front();
        }
    }

    pub fn stamps_snapshot(&self) -> Arc<StampsSnapshot> {
        Arc::clone(&self.published_snapshot)
    }

    pub fn snapshot_at(&self, position: u64) -> Option<Arc<StampsSnapshot>> {
        self.snapshot_ring
            .iter()
            .rev()
            .find(|s| s.position == position)
            .cloned()
    }

    pub fn last_touched_partitions(&self) -> &[PartitionId] {
        &self.last_touched_partitions
    }

    pub fn incarnation(&self) -> u64 {
        self.incarnation
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn durable_position(&self) -> u64 {
        if self.durability_mode == DurabilityModeFlag::Ephemeral {
            0
        } else {
            self.durable_position
        }
    }

    pub fn durability_mode(&self) -> DurabilityModeFlag {
        self.durability_mode
    }

    pub fn effective_gate_pos(&self) -> u64 {
        match self.durability_mode {
            DurabilityModeFlag::Ephemeral => self.position,
            DurabilityModeFlag::AsyncArchive | DurabilityModeFlag::SyncArchive => {
                self.durable_position
            }
        }
    }

    /// Returns durable unshipped commit-group batches (`batch_end > after_d`) directly from
    /// SQLite so the off-writer archive shipper recovers crash-idempotently after any kill!
    pub fn read_unshipped_commit_batches(
        &self,
        after_d: u64,
        limit: usize,
    ) -> Result<Vec<CommitGroupLogBatch>, String> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT batch_start, batch_end FROM t3_commit_batches
                 WHERE batch_end > ?1 ORDER BY batch_start ASC LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let batches: Vec<(u64, u64)> = stmt
            .query_map(params![after_d as i64, limit as i64], |r| {
                Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;

        let mut out = Vec::with_capacity(batches.len());
        let mut lstmt = self
            .conn
            .prepare_cached(
                "SELECT position, is_erasure, payload FROM t3_logical_log
                 WHERE position >= ?1 AND position <= ?2 ORDER BY position ASC",
            )
            .map_err(|e| e.to_string())?;
        for (start, end) in batches {
            let recs = lstmt
                .query_map(params![start as i64, end as i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)? as u64,
                        r.get::<_, i64>(1)? != 0,
                        r.get::<_, Vec<u8>>(2)?,
                    ))
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            out.push(CommitGroupLogBatch {
                batch_start: start,
                batch_end: end,
                records: recs,
            });
        }
        Ok(out)
    }

    /// Advances durable position `D` through the writer actor and prunes local `t3_logical_log`
    /// and `t3_commit_batches` strictly where `<= new_d` (`LLP 5000.007 D2.2`).
    pub fn advance_durable(&mut self, new_d: u64) -> Result<u64, String> {
        if self.durability_mode == DurabilityModeFlag::Ephemeral {
            return Ok(0);
        }
        let target = self.durable_position.max(new_d.min(self.position));
        if target > self.durable_position {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            tx.execute(
                "UPDATE t3_meta SET durable_position = ?1 WHERE id = 1",
                params![target as i64],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "DELETE FROM t3_logical_log WHERE position <= ?1",
                params![target as i64],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "DELETE FROM t3_commit_batches WHERE batch_end <= ?1",
                params![target as i64],
            )
            .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            self.durable_position = target;
            self.publish_snapshot();
        }
        Ok(self.durable_position)
    }

    pub fn last_decision_statements(&self) -> usize {
        self.last_decision_statements
    }

    pub fn last_reply_sql_queries(&self) -> usize {
        self.last_reply_sql_queries
    }

    pub fn set_schema_release(&mut self, manifest: snapback6_schema::releases::ReleaseManifest) {
        self.schema.release = Some(manifest);
    }

    pub fn register_installation(
        &mut self,
        account_id: &str,
        installation: Installation,
    ) -> Result<(), String> {
        if self.installations.contains_key(&installation) {
            return Ok(());
        }
        let ihex = hex_encode(&installation);
        let genesis = genesis_chain(&installation, self.incarnation);
        self.conn
            .execute(
                "INSERT OR IGNORE INTO t3_installations
                 (installation_hex, account_id, frontier, chain, attached_version, attached_set_json)
                 VALUES (?1, ?2, 0, ?3, 0, '[]')",
                params![ihex, account_id, genesis.as_slice()],
            )
            .map_err(|e| e.to_string())?;
        let empty_digest = attached_units_digest(&[]);
        self.installations.insert(
            installation,
            CachedInstallation {
                account_id: account_id.to_owned(),
                frontier: 0,
                chain: genesis,
                verdicts: BTreeMap::new(),
                attached_version: 0,
                attached_set: BTreeSet::new(),
                attached_digest: empty_digest,
                prev_attached_version: None,
                prev_attached_set: BTreeSet::new(),
            },
        );
        Ok(())
    }

    pub fn schema(&self) -> &Tier3Schema {
        &self.schema
    }

    pub fn can_read(&self, account_id: &str, partition: &PartitionId, now_ms: i64) -> bool {
        match partition {
            PartitionId::Everyone => true,
            PartitionId::Account(owner) => owner == account_id,
            PartitionId::Root { .. } => {
                let mut cur = Some(partition);
                while let Some(p) = cur {
                    let Some(meta) = self.partitions.get(p) else {
                        return false;
                    };
                    if meta.deleted_at_pos.is_some() {
                        return false;
                    }
                    if let Some(m) = self
                        .memberships_by_account
                        .get(account_id)
                        .and_then(|map| map.get(p))
                        && m.expires_at.is_none_or(|exp| now_ms < exp)
                    {
                        return true;
                    }
                    cur = meta.parent.as_ref();
                }
                false
            }
        }
    }

    fn is_owner(&self, account_id: &str, partition: &PartitionId, now_ms: i64) -> bool {
        match partition {
            PartitionId::Account(owner) => owner == account_id,
            PartitionId::Everyone => false,
            PartitionId::Root { .. } => {
                let Some(meta) = self.partitions.get(partition) else {
                    return false;
                };
                if meta.deleted_at_pos.is_some() {
                    return false;
                }
                if let Some(m) = self
                    .memberships_by_account
                    .get(account_id)
                    .and_then(|map| map.get(partition))
                    && m.role == Role::Owner
                    && m.expires_at.is_none_or(|exp| now_ms < exp)
                {
                    return true;
                }
                if let Some(parent) = &meta.parent {
                    return self.is_owner(account_id, parent, now_ms);
                }
                false
            }
        }
    }

    fn owner_count(&self, partition: &PartitionId, now_ms: i64) -> usize {
        self.members_by_partition
            .get(partition)
            .map(|m| {
                m.values()
                    .filter(|cm| cm.role == Role::Owner && cm.expires_at.is_none_or(|e| now_ms < e))
                    .count()
            })
            .unwrap_or(0)
    }

    fn group_spec(&self, partition: &PartitionId) -> Option<&crate::types::Tier3GroupSpec> {
        match partition {
            PartitionId::Root { group, .. } => self.schema.groups.get(group),
            PartitionId::Account(_) => self.schema.groups.get("account"),
            PartitionId::Everyone => self.schema.groups.get("everyone"),
        }
    }

    fn lazy_config(
        &self,
        partition: &PartitionId,
        collection: &str,
    ) -> Option<&crate::types::LazyCollectionConfig> {
        self.group_spec(partition)
            .and_then(|g| g.lazy_collections.get(collection))
    }

    fn initial_units_for(&self, partition: &PartitionId) -> Vec<UnitId> {
        let mut units = vec![UnitId::PartitionEager(partition.clone())];
        if let Some(gs) = self.group_spec(partition) {
            for (coll, cfg) in &gs.lazy_collections {
                let tail = self
                    .active_segments
                    .get(&(partition.clone(), coll.clone()))
                    .copied()
                    .unwrap_or(0);
                let hold = cfg.hold_newest.max(1);
                let start = tail.saturating_sub(hold - 1);
                for seg in start..=tail {
                    units.push(UnitId::Segment {
                        partition: partition.clone(),
                        collection: coll.clone(),
                        segment_index: seg,
                    });
                }
            }
        }
        units
    }

    /// Handle a Tier-3 sync request using in-memory partition/unit stamps so idle replies
    /// over 801 attached partitions execute in well under `0.1 ms` (`LLP 5000` §9) with
    /// zero SQLite queries when unchanged, and group-commits all actions in `req.actions`
    /// in ONE `PRAGMA synchronous = FULL` `IMMEDIATE` transaction!
    pub fn handle_sync(
        &mut self,
        account_id: &str,
        now_ms: i64,
        req: &Tier3SyncRequest,
    ) -> Result<Tier3SyncReply, String> {
        self.last_reply_sql_queries = 0;
        self.last_touched_partitions.clear();

        if req.incarnation != self.incarnation {
            let (restored_frontier, restored_chain, preserved_verdicts) =
                if let Some(inst) = self.installations.get(&req.installation) {
                    if inst.account_id == account_id {
                        let list: Vec<Tier3Outcome> = inst
                            .verdicts
                            .range(req.first_number..)
                            .map(|(_, o)| o.clone())
                            .collect();
                        (inst.frontier, inst.chain, list)
                    } else {
                        (0, genesis_chain(&req.installation, self.incarnation), Vec::new())
                    }
                } else {
                    (0, genesis_chain(&req.installation, self.incarnation), Vec::new())
                };
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
                server_incarnation: self.incarnation,
                restored_frontier,
                restored_chain,
                preserved_verdicts,
            }));
        }
        if req.base > self.position {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::WrongBase));
        }

        if let Some(rel) = &self.schema.release
            && req.schema_family != 0
            && req.schema_family < rel.schema.family
        {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::FamilyRetired {
                min_schema_family: rel.schema.family,
            }));
        }

        // Fast O(1) idle short-circuit for pure read polls with zero actions, zero attaches/releases,
        // and unchanged directory/attached units (`LLP 5000 §9`: <= 0.1ms over 801 partitions!).
        if req.actions.is_empty()
            && req.want_attach.is_empty()
            && req.want_release.is_empty()
            && req.transfers.is_empty()
            && req.behind_units.is_empty()
            && let Some(inst) = self.installations.get(&req.installation)
        {
            if inst.account_id != account_id {
                return Ok(Tier3SyncReply::Refused(Tier3Refusal::Unauthorized));
            }
            let expected_chain = if req.first_number == 1 {
                genesis_chain(&req.installation, self.incarnation)
            } else if let Some(prev) = inst.verdicts.get(&(req.first_number - 1)) {
                prev.chain
            } else {
                return Ok(Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                    server_frontier: inst.frontier,
                    server_chain: inst.chain,
                    matched_verdicts: Vec::new(),
                }));
            };
            if req.chain != expected_chain {
                return Ok(Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                    server_frontier: inst.frontier,
                    server_chain: inst.chain,
                    matched_verdicts: Vec::new(),
                }));
            }
            let dir_changed = self
                .account_dir_stamp
                .get(account_id)
                .copied()
                .unwrap_or(0)
                > req.base;
            let empty_digest = attached_units_digest(&[]);
            let version_ok = if req.attached_units.is_empty() {
                (req.attached_version == 0 && inst.attached_set.is_empty())
                    || (req.attached_version == inst.attached_version
                        && req.attached_digest == inst.attached_digest)
            } else {
                req.attached_units.len() == inst.attached_set.len()
                    && req.attached_units.iter().all(|u| inst.attached_set.contains(u))
            };
            if !dir_changed && version_ok {
                let mut any_auth_changed = false;
                let mut fast_changed: Vec<UnitId> = Vec::new();
                for u in &inst.attached_set {
                    if let Some(p) = u.partition()
                        && (self.partition_auth_stamp.get(p).copied().unwrap_or(0) > req.base
                            || !self.can_read(account_id, p, now_ms))
                    {
                        any_auth_changed = true;
                        break;
                    }
                    if u == &UnitId::AccountRoots
                        && let Some(acct_parts) = self.memberships_by_account.get(account_id)
                        && acct_parts
                            .values()
                            .any(|m| m.expires_at.is_some_and(|exp| now_ms >= exp))
                    {
                        any_auth_changed = true;
                        break;
                    }
                    if self.unit_stamp.get(u).copied().unwrap_or(0) > req.base {
                        fast_changed.push(u.clone());
                    }
                }
                if !any_auth_changed {
                    let reply_digest = if inst.attached_set.is_empty() {
                        empty_digest
                    } else {
                        inst.attached_digest
                    };
                    let frontier = inst.frontier;
                    let chain = inst.chain;
                    let attached_version = inst.attached_version;
                    let budget = if req.max_reply_bytes == 0 {
                        usize::MAX
                    } else {
                        req.max_reply_bytes as usize
                    };
                    let mut used_bytes = 128usize;
                    let mut admitted_any_unit = false;
                    let mut unit_deltas = Vec::with_capacity(fast_changed.len());
                    let mut deferred_units = Vec::new();
                    let empty_dir: [DirectoryDelta; 0] = [];
                    let empty_det = BTreeSet::new();
                    for unit in fast_changed {
                        let rows = self.query_unit_delta_sql(
                            account_id,
                            &unit,
                            req.base,
                            now_ms,
                            &empty_dir,
                            &empty_det,
                        )?;
                        if !rows.is_empty() {
                            let delta_bytes: usize = rows
                                .iter()
                                .map(|r| {
                                    32 + r.collection.len()
                                        + r.key.len()
                                        + r.value.as_ref().map_or(0, Vec::len)
                                })
                                .sum();
                            if admitted_any_unit && used_bytes + delta_bytes > budget {
                                deferred_units.push(unit);
                                continue;
                            }
                            used_bytes += delta_bytes;
                            admitted_any_unit = true;
                            unit_deltas.push(UnitDelta {
                                unit,
                                cut: self.position,
                                rows,
                            });
                        }
                    }
                    return Ok(Tier3SyncReply::Ok(Tier3SyncResponse {
                        incarnation: self.incarnation,
                        installation: req.installation,
                        base: req.base,
                        position: self.position,
                        durable_position: self.durable_position(),
                        durability_mode: self.durability_mode,
                        frontier,
                        chain,
                        attached_version,
                        attached_digest: reply_digest,
                        outcomes: Vec::new(),
                        directory_deltas: Vec::new(),
                        detached_partitions: Vec::new(),
                        unit_deltas,
                        staged_pages: Vec::new(),
                        deferred_units,
                    }));
                }
            }
        }

        let (
            mut frontier,
            mut chain,
            mut verdicts,
            mut attached_version,
            mut attached_set,
            mut prev_attached_version,
            mut prev_attached_set,
        ) = match self.installations.get(&req.installation).cloned() {
            Some(st) => {
                if st.account_id != account_id {
                    return Ok(Tier3SyncReply::Refused(Tier3Refusal::Unauthorized));
                }
                (
                    st.frontier,
                    st.chain,
                    st.verdicts,
                    st.attached_version,
                    st.attached_set,
                    st.prev_attached_version,
                    st.prev_attached_set,
                )
            }
            None => (
                0,
                genesis_chain(&req.installation, self.incarnation),
                BTreeMap::new(),
                0,
                BTreeSet::new(),
                None,
                BTreeSet::new(),
            ),
        };

        let expected_chain_before = if req.first_number == 1 {
            genesis_chain(&req.installation, self.incarnation)
        } else if let Some(prev) = verdicts.get(&(req.first_number - 1)) {
            prev.chain
        } else {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                server_frontier: frontier,
                server_chain: chain,
                matched_verdicts: Vec::new(),
            }));
        };
        if req.chain != expected_chain_before {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                server_frontier: frontier,
                server_chain: chain,
                matched_verdicts: Vec::new(),
            }));
        }

        let mut probe_chain = req.chain;
        let mut matched_verdicts = Vec::new();
        for (idx, sub) in req.actions.iter().enumerate() {
            let num = req.first_number + idx as u64;
            let op_bytes = sub.action.encode_binary();
            probe_chain = next_chain(&probe_chain, &sub.salt, &op_bytes);
            if num <= frontier {
                match verdicts.get(&num) {
                    Some(existing) if existing.chain == probe_chain => {
                        matched_verdicts.push(existing.clone());
                    }
                    _ => {
                        return Ok(Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                            server_frontier: frontier,
                            server_chain: chain,
                            matched_verdicts,
                        }));
                    }
                }
            }
        }

        // Reconcile idempotent server-stored attached set (`LLP 5000.007 D1.2`).
        if !req.attached_units.is_empty() {
            let next_set: BTreeSet<UnitId> = req.attached_units.iter().cloned().collect();
            if next_set != attached_set {
                prev_attached_version = Some(attached_version);
                prev_attached_set = attached_set;
                attached_set = next_set;
                attached_version += 1;
            }
        } else if req.attached_version != 0 {
            let cur_vec: Vec<UnitId> = attached_set.iter().cloned().collect();
            let cur_digest = attached_units_digest(&cur_vec);
            if req.attached_version == attached_version && req.attached_digest == cur_digest {
            } else if prev_attached_version == Some(req.attached_version) {
                let prev_vec: Vec<UnitId> = prev_attached_set.iter().cloned().collect();
                if req.attached_digest == attached_units_digest(&prev_vec) {
                    attached_set = prev_attached_set.clone();
                    attached_version = req.attached_version;
                } else {
                    return Ok(Tier3SyncReply::Refused(
                        Tier3Refusal::AttachedResyncRequired {
                            server_attached_version: attached_version,
                        },
                    ));
                }
            } else {
                return Ok(Tier3SyncReply::Refused(
                    Tier3Refusal::AttachedResyncRequired {
                        server_attached_version: attached_version,
                    },
                ));
            }
        }

        let budget = if req.max_reply_bytes == 0 {
            usize::MAX
        } else {
            req.max_reply_bytes as usize
        };
        let mut used_bytes = 128usize;

        // 1. Group-commit new submitted actions in ONE `PRAGMA synchronous = FULL` transaction!
        let ihex = hex_encode(&req.installation);
        let mut outcomes = Vec::new();
        let mut new_to_decide = Vec::new();
        for (idx, sub) in req.actions.iter().enumerate() {
            let num = req.first_number + idx as u64;
            if num <= frontier {
                if let Some(existing) = verdicts.get(&num) {
                    outcomes.push(existing.clone());
                    used_bytes += 96;
                }
                continue;
            }
            if (!outcomes.is_empty() || !new_to_decide.is_empty()) && used_bytes + 128 > budget {
                break;
            }
            new_to_decide.push((num, sub));
            used_bytes += 96;
        }

        if !new_to_decide.is_empty() {
            let group_outcomes = self.decide_group_commit_sql(
                account_id,
                req.installation,
                &ihex,
                &mut frontier,
                &mut chain,
                now_ms,
                &new_to_decide,
            )?;
            for outcome in group_outcomes {
                verdicts.insert(outcome.number, outcome.clone());
                outcomes.push(outcome);
            }
            self.publish_snapshot();
        }

        // 2. Directory deltas (check in-memory `account_dir_stamp` first — zero SQL if unchanged!).
        let mut directory_deltas = Vec::new();
        if self
            .account_dir_stamp
            .get(account_id)
            .copied()
            .unwrap_or(0)
            > req.base
        {
            self.last_reply_sql_queries += 1;
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT payload FROM t3_dir_log
                     WHERE account_id = ?1 AND dir_pos > ?2
                     ORDER BY seq ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![account_id, req.base as i64], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for r in rows {
                let json = r.map_err(|e| e.to_string())?;
                let delta: DirectoryDelta = serde_json::from_str(&json).map_err(|e| e.to_string())?;
                directory_deltas.push(delta);
            }
        }

        // 3. Fast in-memory detach & unit stamp check (`LLP 5000` §9: O(attached) memory scan!).
        let mut detached_set = BTreeSet::new();
        for unit in &attached_set {
            if let Some(p) = unit.partition()
                && !self.can_read(account_id, p, now_ms)
            {
                detached_set.insert(p.clone());
            }
        }
        if attached_set.contains(&UnitId::AccountRoots)
            && let Some(acct_parts) = self.memberships_by_account.get(account_id)
        {
            for (p, m) in acct_parts {
                if let Some(meta) = self.partitions.get(p)
                    && meta.deleted_at_pos.is_some_and(|dp| dp > req.base)
                {
                    detached_set.insert(p.clone());
                }
                if m.expires_at.is_some_and(|exp| now_ms >= exp) {
                    detached_set.insert(p.clone());
                }
            }
        }
        let detached_partitions: Vec<PartitionId> = detached_set.iter().cloned().collect();

        let mut next_attached = attached_set.clone();
        for rel in &req.want_release {
            next_attached.remove(rel);
        }
        next_attached.retain(|u| u.partition().is_none_or(|p| !detached_set.contains(p)));

        let behind_map: BTreeMap<&UnitId, u64> =
            req.behind_units.iter().map(|(u, c)| (u, *c)).collect();

        let mut changed_units = Vec::new();
        for unit in &next_attached {
            if let Some(p) = unit.partition()
                && (detached_set.contains(p) || !self.can_read(account_id, p, now_ms))
            {
                continue;
            }
            let unit_base = behind_map.get(unit).copied().unwrap_or(req.base);
            let stamp = self.unit_stamp.get(unit).copied().unwrap_or(0);
            if stamp > unit_base || (unit == &UnitId::AccountRoots && !detached_set.is_empty()) {
                changed_units.push((unit.clone(), unit_base));
            }
        }
        changed_units.sort_by(|a, b| a.0.cmp(&b.0));

        // 4. Query SQLite ONLY for units whose in-memory stamp > unit_base!
        let mut unit_deltas = Vec::new();
        let mut deferred_units = Vec::new();
        let mut admitted_any_unit = false;
        for (unit, unit_base) in changed_units {
            let rows = self.query_unit_delta_sql(
                account_id,
                &unit,
                unit_base,
                now_ms,
                &directory_deltas,
                &detached_set,
            )?;
            if !rows.is_empty() {
                let delta_bytes: usize = rows
                    .iter()
                    .map(|r| 32 + r.collection.len() + r.key.len() + r.value.as_ref().map_or(0, Vec::len))
                    .sum();
                if admitted_any_unit && used_bytes + delta_bytes > budget {
                    deferred_units.push(unit);
                    continue;
                }
                used_bytes += delta_bytes;
                admitted_any_unit = true;
                unit_deltas.push(UnitDelta {
                    unit,
                    cut: self.position,
                    rows,
                });
            }
        }

        // 5. Stateless client-owned `(collection, row_key)` keyset transfers with finite `catchup_end_pos`!
        let page_limit = (req.page_rows_limit as usize).max(1);
        let mut transfer_inputs: Vec<TransferCursor> = req.transfers.clone();
        let in_flight: BTreeSet<UnitId> = transfer_inputs.iter().map(|t| t.unit.clone()).collect();
        for unit in &req.want_attach {
            if !in_flight.contains(unit) {
                transfer_inputs.push(TransferCursor {
                    unit: unit.clone(),
                    start_pos: self.position,
                    catchup_end_pos: None,
                    last_collection: None,
                    last_key: None,
                    last_catchup_pos: self.position,
                    phase: TransferPhase::Scan,
                });
            }
        }

        let mut staged_pages = Vec::new();
        for cursor in transfer_inputs {
            if let Some(p) = cursor.unit.partition()
                && !self.can_read(account_id, p, now_ms)
            {
                continue;
            }
            let page = self.serve_keyset_transfer_sql(account_id, &cursor, page_limit, now_ms)?;
            let page_bytes: usize = 64
                + page
                    .rows
                    .iter()
                    .map(|(c, k, v)| 24 + c.len() + k.len() + v.len())
                    .sum::<usize>()
                + page
                    .tombstones
                    .iter()
                    .map(|(c, k)| 16 + c.len() + k.len())
                    .sum::<usize>();
            if admitted_any_unit && used_bytes + page_bytes > budget {
                deferred_units.push(cursor.unit.clone());
                continue;
            }
            used_bytes += page_bytes;
            admitted_any_unit = true;
            if page.publish {
                next_attached.insert(cursor.unit.clone());
            }
            staged_pages.push(page);
        }

        if next_attached != attached_set {
            prev_attached_version = Some(attached_version);
            prev_attached_set = attached_set;
            attached_set = next_attached;
            attached_version += 1;
        }
        let att_vec: Vec<UnitId> = attached_set.iter().cloned().collect();
        let attached_digest = attached_units_digest(&att_vec);

        // Persist updated attached set only when version changed (never on steady-state polls!).
        let prev_cached_ver = self
            .installations
            .get(&req.installation)
            .map(|c| c.attached_version);
        if prev_cached_ver != Some(attached_version) {
            let ihex = hex_encode(&req.installation);
            let att_json = serde_json::to_string(&att_vec).unwrap_or_else(|_| "[]".into());
            let _ = self.conn.execute(
                "INSERT INTO t3_installations
                 (installation_hex, account_id, frontier, chain, attached_version, attached_set_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(installation_hex) DO UPDATE SET
                   attached_version = excluded.attached_version,
                   attached_set_json = excluded.attached_set_json",
                params![
                    ihex,
                    account_id,
                    frontier as i64,
                    chain.as_slice(),
                    attached_version as i64,
                    att_json
                ],
            );
        }

        self.installations.insert(
            req.installation,
            CachedInstallation {
                account_id: account_id.to_owned(),
                frontier,
                chain,
                verdicts,
                attached_version,
                attached_set,
                attached_digest,
                prev_attached_version,
                prev_attached_set,
            },
        );

        Ok(Tier3SyncReply::Ok(Tier3SyncResponse {
            incarnation: self.incarnation,
            installation: req.installation,
            base: req.base,
            position: self.position,
            durable_position: self.durable_position(),
            durability_mode: self.durability_mode,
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
        }))
    }

    /// Cross-client writer group-commit coalescing (`LLP 5000.007 D2.1`):
    /// drains multiple queued concurrent client sync requests into **ONE** `PRAGMA synchronous = FULL`
    /// `BEGIN IMMEDIATE ... COMMIT` transaction and **ONE** `t3_commit_batches` fsync span,
    /// then publishes one `Arc<StampsSnapshot>` and builds every client's exact reply!
    pub fn handle_sync_group_batch(
        &mut self,
        batch: &[(&str, i64, &Tier3SyncRequest)],
    ) -> Result<Vec<Tier3SyncReply>, String> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        if batch.len() == 1 {
            let (acct, now, req) = batch[0];
            return Ok(vec![self.handle_sync(acct, now, req)?]);
        }

        // Phase 1: pre-validate write-bearing requests & collect all new actions to commit in ONE tx!
        let mut pre_refused: Vec<Option<Tier3SyncReply>> = vec![None; batch.len()];
        let mut coalesced_writes: Vec<(usize, String, Installation, u64, i64, crate::types::Tier3SubmittedAction)> =
            Vec::new();
        let mut simulated_frontier: HashMap<Installation, (u64, Chain)> = HashMap::new();

        for (idx, &(acct, now_ms, req)) in batch.iter().enumerate() {
            if req.incarnation != self.incarnation
                || req.base > self.position
                || req.actions.is_empty()
            {
                continue;
            }
            if let Some(rel) = &self.schema.release
                && req.schema_family != 0
                && req.schema_family < rel.schema.family
            {
                continue;
            }
            let Some(inst) = self.installations.get(&req.installation) else {
                continue;
            };
            if inst.account_id != acct {
                continue;
            }
            let (cur_f, cur_c) = simulated_frontier
                .get(&req.installation)
                .copied()
                .unwrap_or((inst.frontier, inst.chain));
            let expected_before = if req.first_number == 1 {
                genesis_chain(&req.installation, self.incarnation)
            } else if req.first_number - 1 == cur_f {
                cur_c
            } else if let Some(prev) = inst.verdicts.get(&(req.first_number - 1)) {
                prev.chain
            } else {
                continue;
            };
            if req.chain != expected_before {
                continue;
            }
            let mut probe = req.chain;
            let mut valid = true;
            let mut local_adds = Vec::new();
            for (i, sub) in req.actions.iter().enumerate() {
                let num = req.first_number + i as u64;
                probe = next_chain(&probe, &sub.salt, &sub.action.encode_binary());
                if num <= cur_f {
                    if inst.verdicts.get(&num).is_none_or(|v| v.chain != probe) {
                        valid = false;
                        break;
                    }
                } else {
                    local_adds.push((num, sub.clone()));
                }
            }
            if valid && !local_adds.is_empty() {
                let mut f_next = cur_f;
                let mut c_next = cur_c;
                for (num, sub) in local_adds {
                    c_next = next_chain(&c_next, &sub.salt, &sub.action.encode_binary());
                    f_next = num;
                    coalesced_writes.push((idx, acct.to_owned(), req.installation, num, now_ms, sub));
                }
                simulated_frontier.insert(req.installation, (f_next, c_next));
            }
        }

        // Phase 2: commit ALL coalesced actions from ALL concurrent clients in ONE `synchronous=FULL` tx!
        if !coalesced_writes.is_empty() {
            let batch_start = self.position + 1;
            self.last_touched_partitions.clear();
            let mut total_stmts = 0usize;
            let mut touched_installs: HashMap<Installation, (String, u64, Chain)> = HashMap::new();

            self.conn
                .execute_batch("BEGIN IMMEDIATE;")
                .map_err(|e| e.to_string())?;
            let tx_res: Result<(), String> = (|| {
                for (_, actor, inst_id, num, now_ms, sub) in &coalesced_writes {
                    let ihex = hex_encode(inst_id);
                    let prev_chain = touched_installs
                        .get(inst_id)
                        .map(|(_, _, c)| *c)
                        .or_else(|| self.installations.get(inst_id).map(|st| st.chain))
                        .unwrap_or_else(|| genesis_chain(inst_id, self.incarnation));
                    let op_bytes = sub.action.encode_binary();
                    let next_c = next_chain(&prev_chain, &sub.salt, &op_bytes);
                    let next_pos = self.position + 1;
                    let mut stmts = 0usize;
                    let dec =
                        self.apply_one_in_tx(actor, next_pos, *now_ms, &sub.action, &mut stmts)?;
                    let meta_json = encode_verdict_meta(
                        dec.app_reason,
                        &dec.written_units,
                        &dec.server_stamps,
                        &dec.resolved_writes,
                    );
                    self.conn
                        .execute(
                            "INSERT INTO t3_verdicts (installation_hex, number, accepted, reason, position, chain, meta_json)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                            params![
                                ihex,
                                *num as i64,
                                i64::from(dec.accepted),
                                dec.reason as i64,
                                next_pos as i64,
                                next_c.as_slice(),
                                meta_json
                            ],
                        )
                        .map_err(|e| e.to_string())?;
                    let is_erasure = matches!(
                        sub.action,
                        Tier3Action::DeleteRoot { .. } | Tier3Action::RevokeMember { .. }
                    );
                    let decided_effects = matches!(sub.action, Tier3Action::CallOp { .. }).then(|| {
                        DecidedLogEffects {
                            accepted: dec.accepted,
                            reason: dec.reason,
                            app_reason: dec.app_reason,
                            written_units: dec.written_units.clone(),
                            server_stamps: dec.server_stamps.clone(),
                            resolved_writes: dec.resolved_writes.clone(),
                        }
                    });
                    let env = Tier3LogEnvelope {
                        origin_incarnation: self.incarnation,
                        position: next_pos,
                        actor: actor.clone(),
                        installation: *inst_id,
                        action_number: *num,
                        salt: sub.salt,
                        now_ms: self.monotonic_clock_ms,
                        action_bytes: op_bytes,
                        decided_effects,
                    };
                    let env_bytes = serde_json::to_vec(&env).map_err(|e| e.to_string())?;
                    self.conn
                        .execute(
                            "INSERT INTO t3_logical_log (position, is_erasure, payload) VALUES (?1, ?2, ?3)",
                            params![next_pos as i64, i64::from(is_erasure), env_bytes.as_slice()],
                        )
                        .map_err(|e| e.to_string())?;
                    stmts += 2;
                    self.position = next_pos;
                    for tp in dec.touched_partitions {
                        if !self.last_touched_partitions.contains(&tp) {
                            self.last_touched_partitions.push(tp);
                        }
                    }
                    let outcome = Tier3Outcome {
                        number: *num,
                        accepted: dec.accepted,
                        reason: dec.reason,
                        app_reason: dec.app_reason,
                        position: next_pos,
                        chain: next_c,
                        written_units: dec.written_units,
                        server_stamps: dec.server_stamps,
                        resolved_writes: dec.resolved_writes,
                    };
                    if let Some(st) = self.installations.get_mut(inst_id) {
                        st.frontier = *num;
                        st.chain = next_c;
                        st.verdicts.insert(*num, outcome);
                    }
                    touched_installs.insert(*inst_id, (actor.clone(), *num, next_c));
                    total_stmts += stmts;
                }
                let batch_end = self.position;
                if self.durability_mode == DurabilityModeFlag::SyncArchive {
                    self.durable_position = batch_end;
                }
                let persisted_dur = self.durable_position();
                self.conn
                    .execute(
                        "UPDATE t3_meta SET position = ?1, durable_position = ?2, monotonic_clock_ms = ?3 WHERE id = 1",
                        params![batch_end as i64, persisted_dur as i64, self.monotonic_clock_ms],
                    )
                    .map_err(|e| e.to_string())?;
                for (inst_id, (actor, f, c)) in &touched_installs {
                    let ihex = hex_encode(inst_id);
                    self.conn
                        .execute(
                            "INSERT INTO t3_installations (installation_hex, account_id, frontier, chain, attached_version)
                             VALUES (?1, ?2, ?3, ?4, 0)
                             ON CONFLICT(installation_hex) DO UPDATE SET frontier = excluded.frontier, chain = excluded.chain",
                            params![ihex, actor, *f as i64, c.as_slice()],
                        )
                        .map_err(|e| e.to_string())?;
                    total_stmts += 1;
                }
                self.conn
                    .execute(
                        "INSERT INTO t3_commit_batches (batch_start, batch_end) VALUES (?1, ?2)",
                        params![batch_start as i64, batch_end as i64],
                    )
                    .map_err(|e| e.to_string())?;
                total_stmts += 2;
                Ok(())
            })();
            if let Err(e) = tx_res {
                let _ = self.conn.execute_batch("ROLLBACK;");
                return Err(e);
            }
            self.conn
                .execute_batch("COMMIT;")
                .map_err(|e| e.to_string())?;
            self.last_decision_statements = total_stmts / coalesced_writes.len().max(1);
            self.publish_snapshot();
        }

        // Phase 3: build each client's reply cleanly (coalesced actions are now idempotent verdict hits!).
        let mut union_touched = self.last_touched_partitions.clone();
        let mut replies = Vec::with_capacity(batch.len());
        for (idx, &(acct, now_ms, req)) in batch.iter().enumerate() {
            if let Some(refused) = pre_refused[idx].take() {
                replies.push(refused);
            } else {
                replies.push(self.handle_sync(acct, now_ms, req)?);
                for tp in &self.last_touched_partitions {
                    if !union_touched.contains(tp) {
                        union_touched.push(tp.clone());
                    }
                }
            }
        }
        self.last_touched_partitions = union_touched;
        Ok(replies)
    }

    /// Real Tier-2 SQLite index DDL creation (`LLP 5000.007 D4`).
    pub fn ensure_server_index(&mut self, idx: &ServerIndexSpec) -> Result<(), String> {
        let safe_name: String = idx
            .name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
            .collect();
        let sql = format!(
            "CREATE INDEX IF NOT EXISTS idx_t3_rel_{safe_name} ON t3_rows (collection, partition_key, updated_pos)"
        );
        self.conn.execute_batch(&sql).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Real bounded server-side expiry sweep (`LLP 5000.007 D3.3`):
    /// removes expired `t3_memberships` rows inside an `IMMEDIATE` transaction, emits
    /// `attached: false` `t3_dir_log` entries, updates stamps, and publishes a fresh `StampsSnapshot`!
    pub fn sweep_expired_memberships_sql(
        &mut self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<PartitionId>, String> {
        let effective_now = self.monotonic_clock_ms.max(now_ms);
        let mut expired: Vec<(PartitionId, String)> = Vec::new();
        for (p, members) in &self.members_by_partition {
            for (acct, m) in members {
                if m.expires_at.is_some_and(|exp| effective_now >= exp) {
                    expired.push((p.clone(), acct.clone()));
                    if expired.len() >= limit.max(1) {
                        break;
                    }
                }
            }
            if expired.len() >= limit.max(1) {
                break;
            }
        }
        if expired.is_empty() {
            return Ok(Vec::new());
        }
        self.monotonic_clock_ms = effective_now;
        let batch_start = self.position + 1;
        let sweep_inst = [0xFEu8; 16];
        let sweep_ihex = hex_encode(&sweep_inst);
        let mut sweep_frontier = self
            .installations
            .get(&sweep_inst)
            .map(|st| st.frontier)
            .unwrap_or(0);
        let mut sweep_chain = self
            .installations
            .get(&sweep_inst)
            .map(|st| st.chain)
            .unwrap_or_else(|| genesis_chain(&sweep_inst, self.incarnation));
        let mut touched = Vec::new();
        self.conn
            .execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| e.to_string())?;
        let res: Result<(), String> = (|| {
            for (p, acct) in &expired {
                let next_pos = self.position + 1;
                sweep_frontier += 1;
                let pk = p.canonical_key();
                let act = Tier3Action::RevokeMember {
                    partition: p.clone(),
                    target_account: acct.clone(),
                };
                let act_bytes = act.encode_binary();
                let salt = [0xEEu8; 8];
                sweep_chain = next_chain(&sweep_chain, &salt, &act_bytes);
                self.conn
                    .execute(
                        "DELETE FROM t3_memberships WHERE partition_key = ?1 AND account_id = ?2",
                        params![pk, acct],
                    )
                    .map_err(|e| e.to_string())?;
                let delta = DirectoryDelta {
                    dir_pos: next_pos,
                    partition: p.clone(),
                    parent_partition: None,
                    attached: false,
                    role: None,
                    expires_at: None,
                    order_key: 0,
                    initial_units: Vec::new(),
                };
                let djson = serde_json::to_string(&delta).map_err(|e| e.to_string())?;
                self.conn
                    .execute(
                        "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                        params![next_pos as i64, acct, djson],
                    )
                    .map_err(|e| e.to_string())?;
                let env = Tier3LogEnvelope {
                    origin_incarnation: self.incarnation,
                    position: next_pos,
                    actor: "__snapback_service__".into(),
                    installation: sweep_inst,
                    action_number: sweep_frontier,
                    salt,
                    now_ms: effective_now,
                    action_bytes: act_bytes,
                    decided_effects: None,
                };
                let env_bytes = serde_json::to_vec(&env).map_err(|e| e.to_string())?;
                self.conn
                    .execute(
                        "INSERT INTO t3_logical_log (position, is_erasure, payload) VALUES (?1, 1, ?2)",
                        params![next_pos as i64, env_bytes.as_slice()],
                    )
                    .map_err(|e| e.to_string())?;
                self.conn
                    .execute(
                        "INSERT OR REPLACE INTO t3_verdicts
                         (installation_hex, number, accepted, reason, position, chain, meta_json)
                         VALUES (?1, ?2, 1, 0, ?3, ?4, '{}')",
                        params![sweep_ihex, sweep_frontier as i64, next_pos as i64, sweep_chain.as_slice()],
                    )
                    .map_err(|e| e.to_string())?;
                if let Some(m) = self.memberships_by_account.get_mut(acct) {
                    m.remove(p);
                }
                if let Some(m) = self.members_by_partition.get_mut(p) {
                    m.remove(acct);
                }
                self.account_dir_stamp.insert(acct.clone(), next_pos);
                self.partition_auth_stamp.insert(p.clone(), next_pos);
                self.unit_stamp.insert(UnitId::AccountRoots, next_pos);
                self.position = next_pos;
                if let Some(st) = self.installations.get_mut(&sweep_inst) {
                    st.frontier = sweep_frontier;
                    st.chain = sweep_chain;
                    st.verdicts.insert(
                        sweep_frontier,
                        Tier3Outcome {
                            number: sweep_frontier,
                            accepted: true,
                            reason: 0,
                            app_reason: 0,
                            position: next_pos,
                            chain: sweep_chain,
                            written_units: Vec::new(),
                            server_stamps: Vec::new(),
                            resolved_writes: Vec::new(),
                        },
                    );
                }
                if !touched.contains(p) {
                    touched.push(p.clone());
                }
            }
            self.conn
                .execute(
                    "INSERT INTO t3_installations
                     (installation_hex, account_id, frontier, chain, attached_version, attached_set_json)
                     VALUES (?1, '__snapback_service__', ?2, ?3, 0, '[]')
                     ON CONFLICT(installation_hex) DO UPDATE SET frontier = excluded.frontier, chain = excluded.chain",
                    params![sweep_ihex, sweep_frontier as i64, sweep_chain.as_slice()],
                )
                .map_err(|e| e.to_string())?;
            self.conn
                .execute(
                    "INSERT INTO t3_commit_batches (batch_start, batch_end) VALUES (?1, ?2)",
                    params![batch_start as i64, self.position as i64],
                )
                .map_err(|e| e.to_string())?;
            if self.durability_mode == DurabilityModeFlag::SyncArchive {
                self.durable_position = self.position;
            }
            let dur = self.durable_position();
            self.conn
                .execute(
                    "UPDATE t3_meta SET position = ?1, durable_position = ?2, monotonic_clock_ms = ?3 WHERE id = 1",
                    params![self.position as i64, dur as i64, self.monotonic_clock_ms],
                )
                .map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = self.conn.execute_batch("ROLLBACK;");
            return Err(e);
        }
        self.conn
            .execute_batch("COMMIT;")
            .map_err(|e| e.to_string())?;
        self.last_touched_partitions = touched.clone();
        self.publish_snapshot();
        Ok(touched)
    }

    /// Disaster restore from an optional `VACUUM INTO` base backup plus commit-group archive
    /// batches (`LLP 5000.007 D2.4`): allocates a strictly new `new_incarnation` (`P13`),
    /// replays every archived `Tier3LogEnvelope` with `position > base_pos`, and **preserves
    /// exact installation frontiers, chains, and verdicts** for chain-equality reconciliation!
    pub fn restore_from_commit_batches(
        base_backup: Option<&Path>,
        dest_path: &Path,
        schema: Tier3Schema,
        new_incarnation: u64,
        durability_mode: DurabilityModeFlag,
        batches: &[CommitGroupLogBatch],
    ) -> Result<Self, String> {
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if dest_path.exists() {
            let _ = std::fs::remove_file(dest_path);
        }
        if let Some(base) = base_backup {
            std::fs::copy(base, dest_path).map_err(|e| e.to_string())?;
        }
        let mut srv = Self::open_with_mode(dest_path, schema, new_incarnation, durability_mode)?;
        if base_backup.is_some() && new_incarnation <= srv.incarnation {
            return Err(format!(
                "P13 violation: restore new_incarnation ({new_incarnation}) must exceed base incarnation ({})",
                srv.incarnation
            ));
        }
        let base_pos = srv.position;
        srv.incarnation = new_incarnation;

        let mut envelopes: Vec<Tier3LogEnvelope> = Vec::new();
        for b in batches {
            for (_pos, _is_erasure, payload) in &b.records {
                let env: Tier3LogEnvelope =
                    serde_json::from_slice(payload).map_err(|e| format!("bad log envelope: {e}"))?;
                if env.position > base_pos {
                    envelopes.push(env);
                }
            }
        }
        envelopes.sort_by_key(|e| e.position);
        envelopes.dedup_by_key(|e| e.position);

        srv.conn
            .execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| e.to_string())?;
        let replay_res: Result<(), String> = (|| {
            for env in &envelopes {
                if env.position != srv.position + 1 {
                    return Err(format!(
                        "non-contiguous restore log: expected position {}, got {}",
                        srv.position + 1,
                        env.position
                    ));
                }
                let action = Tier3Action::decode_binary(&env.action_bytes)
                    .map_err(|_| "corrupt action_bytes in Tier3LogEnvelope".to_string())?;
                let ihex = hex_encode(&env.installation);
                let prev_chain = srv
                    .installations
                    .get(&env.installation)
                    .map(|st| st.chain)
                    .unwrap_or_else(|| genesis_chain(&env.installation, env.origin_incarnation));
                let next_c = next_chain(&prev_chain, &env.salt, &env.action_bytes);
                let mut stmts = 0usize;
                srv.monotonic_clock_ms = srv.monotonic_clock_ms.max(env.now_ms);
                // Effect-logged restore (`LLP 5000.008 D4`): when `decided_effects` is present,
                // apply committed row transitions verbatim without re-executing later Tier-1 rules!
                let dec = if let Some(eff) = &env.decided_effects {
                    if eff.accepted {
                        for rw in &eff.resolved_writes {
                            srv.apply_raw_row_write_sql(
                                &rw.partition,
                                &rw.collection,
                                &rw.key,
                                rw.value.as_deref(),
                                env.position,
                                &mut stmts,
                            )?;
                        }
                    }
                    SqlDecision {
                        accepted: eff.accepted,
                        reason: eff.reason,
                        app_reason: eff.app_reason,
                        written_units: eff.written_units.clone(),
                        server_stamps: eff.server_stamps.clone(),
                        resolved_writes: eff.resolved_writes.clone(),
                        touched_partitions: Vec::new(),
                    }
                } else {
                    srv.apply_one_in_tx(
                        &env.actor,
                        env.position,
                        env.now_ms,
                        &action,
                        &mut stmts,
                    )?
                };
                let meta_json = encode_verdict_meta(
                    dec.app_reason,
                    &dec.written_units,
                    &dec.server_stamps,
                    &dec.resolved_writes,
                );
                srv.conn
                    .execute(
                        "INSERT OR REPLACE INTO t3_verdicts
                         (installation_hex, number, accepted, reason, position, chain, meta_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            ihex,
                            env.action_number as i64,
                            i64::from(dec.accepted),
                            dec.reason as i64,
                            env.position as i64,
                            next_c.as_slice(),
                            meta_json
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                srv.conn
                    .execute(
                        "INSERT INTO t3_installations
                         (installation_hex, account_id, frontier, chain, attached_version, attached_set_json)
                         VALUES (?1, ?2, ?3, ?4, 0, '[]')
                         ON CONFLICT(installation_hex) DO UPDATE SET
                           frontier = excluded.frontier,
                           chain = excluded.chain,
                           attached_version = 0,
                           attached_set_json = '[]'",
                        params![ihex, env.actor, env.action_number as i64, next_c.as_slice()],
                    )
                    .map_err(|e| e.to_string())?;
                let entry = srv
                    .installations
                    .entry(env.installation)
                    .or_insert_with(|| CachedInstallation {
                        account_id: env.actor.clone(),
                        frontier: 0,
                        chain: prev_chain,
                        verdicts: BTreeMap::new(),
                        attached_version: 0,
                        attached_set: BTreeSet::new(),
                        attached_digest: attached_units_digest(&[]),
                        prev_attached_version: None,
                        prev_attached_set: BTreeSet::new(),
                    });
                entry.frontier = env.action_number;
                entry.chain = next_c;
                entry.verdicts.insert(
                    env.action_number,
                    Tier3Outcome {
                        number: env.action_number,
                        accepted: dec.accepted,
                        reason: dec.reason,
                        app_reason: dec.app_reason,
                        position: env.position,
                        chain: next_c,
                        written_units: dec.written_units,
                        server_stamps: dec.server_stamps,
                        resolved_writes: dec.resolved_writes,
                    },
                );
                srv.position = env.position;
            }

            // Reset attached sets & normalize frontier-0 genesis chains to `new_incarnation`!
            for (inst_id, st) in &mut srv.installations {
                st.attached_version = 0;
                st.attached_set.clear();
                st.attached_digest = attached_units_digest(&[]);
                st.prev_attached_version = None;
                st.prev_attached_set.clear();
                let ihex = hex_encode(inst_id);
                if st.frontier == 0 {
                    st.chain = genesis_chain(inst_id, new_incarnation);
                    srv.conn
                        .execute(
                            "UPDATE t3_installations SET chain = ?1, attached_version = 0, attached_set_json = '[]'
                             WHERE installation_hex = ?2",
                            params![st.chain.as_slice(), ihex],
                        )
                        .map_err(|e| e.to_string())?;
                } else {
                    srv.conn
                        .execute(
                            "UPDATE t3_installations SET attached_version = 0, attached_set_json = '[]'
                             WHERE installation_hex = ?1",
                            params![ihex],
                        )
                        .map_err(|e| e.to_string())?;
                }
            }
            let restored_d = if durability_mode == DurabilityModeFlag::Ephemeral {
                0
            } else {
                srv.position
            };
            srv.durable_position = restored_d;
            srv.conn
                .execute(
                    "UPDATE t3_meta SET incarnation = ?1, position = ?2, durable_position = ?3, monotonic_clock_ms = ?4 WHERE id = 1",
                    params![
                        new_incarnation as i64,
                        srv.position as i64,
                        restored_d as i64,
                        srv.monotonic_clock_ms
                    ],
                )
                .map_err(|e| e.to_string())?;
            srv.conn
                .execute("DELETE FROM t3_logical_log", [])
                .map_err(|e| e.to_string())?;
            srv.conn
                .execute("DELETE FROM t3_commit_batches", [])
                .map_err(|e| e.to_string())?;
            Ok(())
        })();
        if let Err(e) = replay_res {
            let _ = srv.conn.execute_batch("ROLLBACK;");
            return Err(e);
        }
        srv.conn
            .execute_batch("COMMIT;")
            .map_err(|e| e.to_string())?;
        srv.publish_snapshot();
        Ok(srv)
    }

    /// Group-commits a batch of decisions inside ONE `PRAGMA synchronous = FULL` `IMMEDIATE`
    /// transaction, writing durable `t3_logical_log` + `t3_commit_batches(batch_start, batch_end)`.
    #[allow(clippy::too_many_arguments)]
    fn decide_group_commit_sql(
        &mut self,
        actor: &str,
        installation: Installation,
        ihex: &str,
        frontier: &mut u64,
        chain: &mut Chain,
        now_ms: i64,
        actions: &[(u64, &crate::types::Tier3SubmittedAction)],
    ) -> Result<Vec<Tier3Outcome>, String> {
        let batch_start = self.position + 1;
        let mut outcomes = Vec::with_capacity(actions.len());
        let mut total_stmts = 0usize;

        self.conn
            .execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| e.to_string())?;

        let body_res: Result<(), String> = (|| {
            for (num, sub) in actions {
                let op_bytes = sub.action.encode_binary();
                let next_c = next_chain(chain, &sub.salt, &op_bytes);
                let next_pos = self.position + 1;
                let mut stmts = 0usize;

                let dec = self.apply_one_in_tx(
                    actor,
                    next_pos,
                    now_ms,
                    &sub.action,
                    &mut stmts,
                )?;

                let meta_json = encode_verdict_meta(
                    dec.app_reason,
                    &dec.written_units,
                    &dec.server_stamps,
                    &dec.resolved_writes,
                );
                self.conn
                    .execute(
                        "INSERT INTO t3_verdicts (installation_hex, number, accepted, reason, position, chain, meta_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            ihex,
                            *num as i64,
                            i64::from(dec.accepted),
                            dec.reason as i64,
                            next_pos as i64,
                            next_c.as_slice(),
                            meta_json
                        ],
                    )
                    .map_err(|e| e.to_string())?;
                stmts += 1;

                // Transactional logical log envelope committed atomically inside same `synchronous=FULL` tx!
                let is_erasure = matches!(
                    sub.action,
                    Tier3Action::DeleteRoot { .. } | Tier3Action::RevokeMember { .. }
                );
                let decided_effects = matches!(sub.action, Tier3Action::CallOp { .. }).then(|| {
                    DecidedLogEffects {
                        accepted: dec.accepted,
                        reason: dec.reason,
                        app_reason: dec.app_reason,
                        written_units: dec.written_units.clone(),
                        server_stamps: dec.server_stamps.clone(),
                        resolved_writes: dec.resolved_writes.clone(),
                    }
                });
                let env = Tier3LogEnvelope {
                    origin_incarnation: self.incarnation,
                    position: next_pos,
                    actor: actor.to_owned(),
                    installation,
                    action_number: *num,
                    salt: sub.salt,
                    now_ms: self.monotonic_clock_ms,
                    action_bytes: op_bytes,
                    decided_effects,
                };
                let env_bytes = serde_json::to_vec(&env).map_err(|e| e.to_string())?;
                self.conn
                    .execute(
                        "INSERT INTO t3_logical_log (position, is_erasure, payload) VALUES (?1, ?2, ?3)",
                        params![next_pos as i64, i64::from(is_erasure), env_bytes.as_slice()],
                    )
                    .map_err(|e| e.to_string())?;
                stmts += 1;

                self.position = next_pos;
                *frontier = *num;
                *chain = next_c;
                for tp in dec.touched_partitions {
                    if !self.last_touched_partitions.contains(&tp) {
                        self.last_touched_partitions.push(tp);
                    }
                }
                outcomes.push(Tier3Outcome {
                    number: *num,
                    accepted: dec.accepted,
                    reason: dec.reason,
                    app_reason: dec.app_reason,
                    position: next_pos,
                    chain: next_c,
                    written_units: dec.written_units,
                    server_stamps: dec.server_stamps,
                    resolved_writes: dec.resolved_writes,
                });
                total_stmts += stmts;
            }

            let batch_end = self.position;
            if self.durability_mode == DurabilityModeFlag::SyncArchive {
                self.durable_position = batch_end;
            }
            let persisted_dur = self.durable_position();
            self.conn
                .execute(
                    "UPDATE t3_meta SET position = ?1, durable_position = ?2, monotonic_clock_ms = ?3 WHERE id = 1",
                    params![batch_end as i64, persisted_dur as i64, self.monotonic_clock_ms],
                )
                .map_err(|e| e.to_string())?;
            self.conn
                .execute(
                    "INSERT INTO t3_installations (installation_hex, account_id, frontier, chain, attached_version)
                     VALUES (?1, ?2, ?3, ?4, 0)
                     ON CONFLICT(installation_hex) DO UPDATE SET frontier = excluded.frontier, chain = excluded.chain",
                    params![ihex, actor, *frontier as i64, chain.as_slice()],
                )
                .map_err(|e| e.to_string())?;
            self.conn
                .execute(
                    "INSERT INTO t3_commit_batches (batch_start, batch_end) VALUES (?1, ?2)",
                    params![batch_start as i64, batch_end as i64],
                )
                .map_err(|e| e.to_string())?;
            total_stmts += 3;
            Ok(())
        })();

        if let Err(e) = body_res {
            let _ = self.conn.execute_batch("ROLLBACK;");
            return Err(e);
        }
        self.conn
            .execute_batch("COMMIT;")
            .map_err(|e| e.to_string())?;
        self.last_decision_statements = total_stmts / actions.len().max(1);
        Ok(outcomes)
    }

    fn role_for_op(&self, actor: &str, p: &PartitionId, now_ms: i64) -> OpRole {
        if actor == "__snapback_service__" {
            return OpRole::Service;
        }
        match p {
            PartitionId::Account(owner) if owner == actor => OpRole::Owner,
            PartitionId::Everyone => OpRole::Member,
            PartitionId::Root { .. } => {
                if self.is_owner(actor, p, now_ms) {
                    OpRole::Owner
                } else if self.can_read(actor, p, now_ms) {
                    OpRole::Member
                } else {
                    OpRole::None
                }
            }
            _ => OpRole::None,
        }
    }

    fn is_collection_closed(&self, collection: &str) -> bool {
        self.schema
            .release
            .as_ref()
            .is_some_and(|r| r.closed_collections().contains(collection))
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_one_in_tx(
        &mut self,
        actor: &str,
        next_pos: u64,
        now_ms: i64,
        action: &Tier3Action,
        stmts: &mut usize,
    ) -> Result<SqlDecision, String> {
        // Monotonic persisted server decision clock (`LLP 5000.008 D4`).
        let effective_now = self.monotonic_clock_ms.max(now_ms);
        self.monotonic_clock_ms = effective_now;
        let now_ms = effective_now;

        match action {
            Tier3Action::CreateRoot {
                group,
                root_id,
                parent_partition,
                root_value,
            } => {
                let Some(gs) = self.schema.groups.get(group).cloned() else {
                    return Ok(SqlDecision::refused(reason::MALFORMED, 0));
                };
                if !gs.by_root {
                    return Ok(SqlDecision::refused(reason::FORBIDDEN, 0));
                }
                if let Some(parent_group) = &gs.through_parent {
                    match parent_partition {
                        Some(PartitionId::Root { group: pg, .. })
                            if pg == parent_group
                                && self.can_read(actor, parent_partition.as_ref().unwrap(), now_ms) => {}
                        _ => return Ok(SqlDecision::refused(reason::FORBIDDEN, 0)),
                    }
                }
                let p = PartitionId::Root {
                    group: group.clone(),
                    root_id: root_id.clone(),
                };
                if self.partitions.contains_key(&p) {
                    return Ok(SqlDecision::refused(reason::EXISTS, 0));
                }
                let pk = p.canonical_key();
                let parent_k = parent_partition.as_ref().map(PartitionId::canonical_key);
                self.conn.execute(
                    "INSERT INTO t3_partitions (partition_key, group_name, parent_key, deleted_at_pos, order_key)
                     VALUES (?1, ?2, ?3, NULL, ?4)",
                    params![pk, group, parent_k, next_pos as i64],
                )
                .map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_memberships (partition_key, account_id, role, expires_at, granted_pos)
                     VALUES (?1, ?2, 0, NULL, ?3)",
                    params![pk, actor, next_pos as i64],
                )
                .map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_rows (partition_key, collection, row_key, value, updated_pos, segment_index, is_root)
                     VALUES (?1, ?2, ?3, ?4, ?5, -1, 1)",
                    params![pk, group, root_id, root_value.as_slice(), next_pos as i64],
                )
                .map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_change_history (pos, partition_key, collection, row_key, segment_index, is_root, value)
                     VALUES (?1, ?2, ?3, ?4, -1, 1, ?5)",
                    params![next_pos as i64, pk, group, root_id, root_value.as_slice()],
                )
                .map_err(|e| e.to_string())?;
                let initial_units = self.initial_units_for(&p);
                let delta = DirectoryDelta {
                    dir_pos: next_pos,
                    partition: p.clone(),
                    parent_partition: parent_partition.clone(),
                    attached: true,
                    role: Some(Role::Owner),
                    expires_at: None,
                    order_key: next_pos as i64,
                    initial_units,
                };
                let djson = serde_json::to_string(&delta).map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                    params![next_pos as i64, actor, djson],
                )
                .map_err(|e| e.to_string())?;
                *stmts += 5;

                if let Some(pp) = parent_partition {
                    self.through_children
                        .entry(pp.clone())
                        .or_default()
                        .insert(p.clone());
                }
                self.partitions.insert(
                    p.clone(),
                    SnapshotPartitionMeta {
                        parent: parent_partition.clone(),
                        deleted_at_pos: None,
                        order_key: next_pos as i64,
                    },
                );
                let cm = SnapshotMembership {
                    role: Role::Owner,
                    expires_at: None,
                };
                self.memberships_by_account
                    .entry(actor.to_owned())
                    .or_default()
                    .insert(p.clone(), cm);
                self.members_by_partition
                    .entry(p.clone())
                    .or_default()
                    .insert(actor.to_owned(), cm);
                self.account_dir_stamp.insert(actor.to_owned(), next_pos);
                self.partition_auth_stamp.insert(p.clone(), next_pos);
                self.root_stamp.insert(p.clone(), next_pos);
                self.unit_stamp.insert(UnitId::AccountRoots, next_pos);

                Ok(SqlDecision::accepted(
                    vec![UnitId::AccountRoots],
                    Vec::new(),
                    Vec::new(),
                    vec![p],
                ))
            }
            Tier3Action::GrantMember {
                partition,
                target_account,
                role,
                expires_at,
            } => {
                if !self.is_owner(actor, partition, now_ms) {
                    return Ok(SqlDecision::refused(reason::FORBIDDEN, 0));
                }
                let pk = partition.canonical_key();
                let role_i = if *role == Role::Owner { 0 } else { 1 };
                self.conn.execute(
                    "INSERT INTO t3_memberships (partition_key, account_id, role, expires_at, granted_pos)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(partition_key, account_id) DO UPDATE SET
                        role = excluded.role,
                        expires_at = excluded.expires_at,
                        granted_pos = excluded.granted_pos",
                    params![pk, target_account, role_i, expires_at, next_pos as i64],
                )
                .map_err(|e| e.to_string())?;
                let (order_key, parent_partition) = self
                    .partitions
                    .get(partition)
                    .map_or((next_pos as i64, None), |m| (m.order_key, m.parent.clone()));
                let initial_units = self.initial_units_for(partition);
                let delta = DirectoryDelta {
                    dir_pos: next_pos,
                    partition: partition.clone(),
                    parent_partition,
                    attached: true,
                    role: Some(*role),
                    expires_at: *expires_at,
                    order_key,
                    initial_units,
                };
                let djson = serde_json::to_string(&delta).map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                    params![next_pos as i64, target_account, djson],
                )
                .map_err(|e| e.to_string())?;
                *stmts += 2;

                let cm = SnapshotMembership {
                    role: *role,
                    expires_at: *expires_at,
                };
                self.memberships_by_account
                    .entry(target_account.clone())
                    .or_default()
                    .insert(partition.clone(), cm);
                self.members_by_partition
                    .entry(partition.clone())
                    .or_default()
                    .insert(target_account.clone(), cm);
                self.account_dir_stamp
                    .insert(target_account.clone(), next_pos);
                self.partition_auth_stamp.insert(partition.clone(), next_pos);
                self.unit_stamp.insert(UnitId::AccountRoots, next_pos);
                Ok(SqlDecision::accepted(
                    vec![UnitId::AccountRoots],
                    Vec::new(),
                    Vec::new(),
                    vec![partition.clone()],
                ))
            }
            Tier3Action::RevokeMember {
                partition,
                target_account,
            } => {
                let is_service_expiry_sweep = actor == "__snapback_service__"
                    && self
                        .members_by_partition
                        .get(partition)
                        .and_then(|m| m.get(target_account))
                        .is_some_and(|mem| mem.expires_at.is_some_and(|exp| now_ms >= exp));
                if !is_service_expiry_sweep && !self.is_owner(actor, partition, now_ms) {
                    return Ok(SqlDecision::refused(reason::FORBIDDEN, 0));
                }
                if !is_service_expiry_sweep
                    && target_account == actor
                    && self.owner_count(partition, now_ms) <= 1
                {
                    return Ok(SqlDecision::refused(reason::FORBIDDEN, 0));
                }
                let pk = partition.canonical_key();
                self.conn.execute(
                    "DELETE FROM t3_memberships WHERE partition_key = ?1 AND account_id = ?2",
                    params![pk, target_account],
                )
                .map_err(|e| e.to_string())?;
                let delta = DirectoryDelta {
                    dir_pos: next_pos,
                    partition: partition.clone(),
                    parent_partition: None,
                    attached: false,
                    role: None,
                    expires_at: None,
                    order_key: 0,
                    initial_units: Vec::new(),
                };
                let djson = serde_json::to_string(&delta).map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                    params![next_pos as i64, target_account, djson],
                )
                .map_err(|e| e.to_string())?;
                *stmts += 2;

                if let Some(map) = self.memberships_by_account.get_mut(target_account) {
                    map.remove(partition);
                }
                if let Some(map) = self.members_by_partition.get_mut(partition) {
                    map.remove(target_account);
                }
                self.account_dir_stamp
                    .insert(target_account.clone(), next_pos);
                self.partition_auth_stamp.insert(partition.clone(), next_pos);
                self.unit_stamp.insert(UnitId::AccountRoots, next_pos);
                Ok(SqlDecision::accepted(
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    vec![partition.clone()],
                ))
            }
            Tier3Action::LeavePartition { partition } => {
                let existing = self
                    .memberships_by_account
                    .get(actor)
                    .and_then(|m| m.get(partition))
                    .copied();
                let Some(m) = existing else {
                    return Ok(SqlDecision::refused(reason::MISSING, 0));
                };
                if m.role == Role::Owner && self.owner_count(partition, now_ms) <= 1 {
                    return Ok(SqlDecision::refused(reason::FORBIDDEN, 0));
                }
                let pk = partition.canonical_key();
                self.conn.execute(
                    "DELETE FROM t3_memberships WHERE partition_key = ?1 AND account_id = ?2",
                    params![pk, actor],
                )
                .map_err(|e| e.to_string())?;
                let delta = DirectoryDelta {
                    dir_pos: next_pos,
                    partition: partition.clone(),
                    parent_partition: None,
                    attached: false,
                    role: None,
                    expires_at: None,
                    order_key: 0,
                    initial_units: Vec::new(),
                };
                let djson = serde_json::to_string(&delta).map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                    params![next_pos as i64, actor, djson],
                )
                .map_err(|e| e.to_string())?;
                *stmts += 2;

                if let Some(map) = self.memberships_by_account.get_mut(actor) {
                    map.remove(partition);
                }
                if let Some(map) = self.members_by_partition.get_mut(partition) {
                    map.remove(actor);
                }
                self.account_dir_stamp.insert(actor.to_owned(), next_pos);
                self.partition_auth_stamp.insert(partition.clone(), next_pos);
                self.unit_stamp.insert(UnitId::AccountRoots, next_pos);
                Ok(SqlDecision::accepted(
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    vec![partition.clone()],
                ))
            }
            Tier3Action::DeleteRoot { partition } => {
                if !self.is_owner(actor, partition, now_ms) {
                    return Ok(SqlDecision::refused(reason::FORBIDDEN, 0));
                }
                // O(1) tombstone only — ZERO per-member `t3_dir_log` loop!
                let pk = partition.canonical_key();
                self.conn.execute(
                    "UPDATE t3_partitions SET deleted_at_pos = ?1 WHERE partition_key = ?2",
                    params![next_pos as i64, pk],
                )
                .map_err(|e| e.to_string())?;
                *stmts += 1;

                if let Some(meta) = self.partitions.get_mut(partition) {
                    meta.deleted_at_pos = Some(next_pos);
                }
                self.partition_auth_stamp.insert(partition.clone(), next_pos);
                self.root_stamp.insert(partition.clone(), next_pos);
                self.unit_stamp.insert(UnitId::AccountRoots, next_pos);
                Ok(SqlDecision::accepted(
                    vec![UnitId::AccountRoots],
                    Vec::new(),
                    Vec::new(),
                    vec![partition.clone()],
                ))
            }
            Tier3Action::RowWrite {
                partition,
                collection,
                key,
                value,
            } => {
                if !self.can_read(actor, partition, now_ms) {
                    return Ok(SqlDecision::refused(reason::FORBIDDEN, 0));
                }
                if self.is_collection_closed(collection) {
                    return Ok(SqlDecision::refused(reason::CLOSED_BY_OPERATION, 0));
                }
                let (wu, stamps) = self.apply_raw_row_write_sql(
                    partition,
                    collection,
                    key,
                    value.as_deref(),
                    next_pos,
                    stmts,
                )?;
                Ok(SqlDecision::accepted(
                    wu,
                    stamps,
                    Vec::new(),
                    vec![partition.clone()],
                ))
            }
            Tier3Action::RowOp {
                partition,
                op_bytes,
            } => {
                if !self.can_read(actor, partition, now_ms) {
                    return Ok(SqlDecision::refused(reason::FORBIDDEN, 0));
                }
                let Ok(op) = Operation::decode(op_bytes) else {
                    return Ok(SqlDecision::refused(reason::MALFORMED, 0));
                };
                if self.is_collection_closed(op.collection()) {
                    return Ok(SqlDecision::refused(reason::CLOSED_BY_OPERATION, 0));
                }
                if let Some(rel) = &self.schema.release {
                    if let Err(code) = rel.schema.admit_operation(&op, false) {
                        return Ok(SqlDecision::refused(code, 0));
                    }
                    if let Err(code) = enforce_declared_bounds(rel, &op) {
                        return Ok(SqlDecision::refused(code, 0));
                    }
                }
                let collection = op.collection().to_owned();
                let key = op.key().to_owned();
                let pk = partition.canonical_key();
                let existing_bytes: Option<Vec<u8>> = self
                    .conn
                    .query_row(
                        "SELECT value FROM t3_rows WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                        params![pk, collection, key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                *stmts += 1;
                let existing = existing_bytes.and_then(|b| Row::decode(&b).ok());
                let next_val = match op {
                    Operation::Add { row, .. } => {
                        if existing.is_some() {
                            return Ok(SqlDecision::refused(reason::EXISTS, 0));
                        }
                        Some(row.encode())
                    }
                    Operation::Put { row, .. } => Some(row.encode()),
                    Operation::PutIfAbsent { row, .. } => match existing {
                        Some(cur) => Some(cur.encode()),
                        None => Some(row.encode()),
                    },
                    Operation::Set { fields, .. } => {
                        let Some(mut cur) = existing else {
                            return Ok(SqlDecision::refused(reason::MISSING, 0));
                        };
                        for (num, val) in fields {
                            cur.fields.insert(num, val);
                        }
                        Some(cur.encode())
                    }
                    Operation::Join { joins, .. } => {
                        let mut cur = existing.unwrap_or_default();
                        for (num, kind, incoming) in joins {
                            let merged = match cur.fields.get(&num) {
                                Some(prev) => kind.apply(Some(prev), &incoming).unwrap_or(incoming),
                                None => incoming,
                            };
                            cur.fields.insert(num, merged);
                        }
                        Some(cur.encode())
                    }
                    Operation::Remove { .. } => None,
                };
                let (wu, stamps) = self.apply_raw_row_write_sql(
                    partition,
                    &collection,
                    &key,
                    next_val.as_deref(),
                    next_pos,
                    stmts,
                )?;
                Ok(SqlDecision::accepted(
                    wu,
                    stamps,
                    Vec::new(),
                    vec![partition.clone()],
                ))
            }
            Tier3Action::ConditionalBackfill {
                partition,
                collection,
                key,
                field_number,
                monotonic_i64,
            } => {
                let pk = partition.canonical_key();
                let existing: Option<(Vec<u8>, i64, bool)> = self
                    .conn
                    .query_row(
                        "SELECT value, segment_index, is_root FROM t3_rows
                         WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                        params![pk, collection, key],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                *stmts += 1;
                let Some((bytes, seg, is_root)) = existing else {
                    return Ok(SqlDecision::refused(reason::MISSING, 0));
                };
                let mut row = Row::decode(&bytes).unwrap_or_default();
                let cur_val = match row.fields.get(field_number) {
                    Some(FieldValue::Int(v)) => Some(*v),
                    _ => None,
                };
                let new_val = cur_val.map_or(*monotonic_i64, |c| c.max(*monotonic_i64));
                row.fields.insert(*field_number, FieldValue::Int(new_val));
                let encoded = row.encode();
                self.conn.execute(
                    "UPDATE t3_rows SET value = ?1, updated_pos = ?2
                     WHERE partition_key = ?3 AND collection = ?4 AND row_key = ?5",
                    params![encoded.as_slice(), next_pos as i64, pk, collection, key],
                )
                .map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_change_history (pos, partition_key, collection, row_key, segment_index, is_root, value)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![next_pos as i64, pk, collection, key, seg, i64::from(is_root), encoded.as_slice()],
                )
                .map_err(|e| e.to_string())?;
                *stmts += 2;
                if let Some(meta) = self.partitions.get_mut(partition) {
                    meta.order_key = meta.order_key.max(new_val);
                }
                let unit = if is_root {
                    self.root_stamp.insert(partition.clone(), next_pos);
                    UnitId::AccountRoots
                } else if seg >= 0 {
                    UnitId::Segment {
                        partition: partition.clone(),
                        collection: collection.clone(),
                        segment_index: seg as u32,
                    }
                } else {
                    UnitId::PartitionEager(partition.clone())
                };
                self.unit_stamp.insert(unit.clone(), next_pos);
                Ok(SqlDecision::accepted(
                    vec![unit],
                    vec![(*field_number, new_val)],
                    Vec::new(),
                    vec![partition.clone()],
                ))
            }
            Tier3Action::CallOp {
                partitions,
                op_id,
                args,
            } => {
                let Some(op) = self
                    .schema
                    .release
                    .as_ref()
                    .and_then(|r| r.operations.get(op_id))
                    .cloned()
                else {
                    return Ok(SqlDecision::refused(reason::UNKNOWN_OP, 0));
                };
                if partitions.len() != op.partition_count as usize {
                    return Ok(SqlDecision::refused(reason::BAD_OP_ARGS, 0));
                }
                let roles: Vec<OpRole> = partitions
                    .iter()
                    .map(|p| self.role_for_op(actor, p, now_ms))
                    .collect();
                let is_service = actor == "__snapback_service__";
                let authorized = match op.caller_policy {
                    CallerPolicy::ServiceOnly => is_service,
                    CallerPolicy::Readers => {
                        !is_service && roles.iter().all(|r| *r != OpRole::None)
                    }
                    CallerPolicy::OwnerOnly => {
                        !is_service
                            && partitions.iter().zip(roles.iter()).all(|(p, r)| match p {
                                PartitionId::Everyone => *r != OpRole::None,
                                _ => *r == OpRole::Owner,
                            })
                    }
                    CallerPolicy::ReadersOrService => {
                        is_service || roles.iter().all(|r| *r != OpRole::None)
                    }
                };
                if !authorized {
                    return Ok(SqlDecision::refused(reason::FORBIDDEN, 0));
                }
                let root_ids: Vec<&str> = partitions
                    .iter()
                    .map(|p| match p {
                        PartitionId::Root { root_id, .. } => root_id.as_str(),
                        _ => "",
                    })
                    .collect();
                let ctx = OpEvalContext {
                    actor,
                    roles: &roles,
                    partition_root_ids: &root_ids,
                    now_ms,
                    args,
                };
                let outcome = {
                    let snap = SqlOpSnapshot {
                        srv: self,
                        actor,
                        now_ms,
                        partitions,
                    };
                    eval_closed_form(&op, &ctx, &snap)
                };
                match outcome {
                    OpEvalOutcome::Refused {
                        reason: code,
                        app_reason,
                    } => Ok(SqlDecision::refused(code, app_reason)),
                    OpEvalOutcome::NotHeld => Ok(SqlDecision::refused(reason::MISSING, 0)),
                    OpEvalOutcome::Unchanged => Ok(SqlDecision::accepted(
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    )),
                    OpEvalOutcome::Changed(mutations) => {
                        // Validate all mutated rows against declared FieldBounds BEFORE mutating!
                        if let Some(rel) = &self.schema.release {
                            for m in &mutations {
                                if let Some(ref row) = m.value
                                    && let Err(code) =
                                        enforce_declared_bounds_on_row(rel, &m.collection, row)
                                {
                                    return Ok(SqlDecision::refused(code, 0));
                                }
                            }
                        }
                        let mut written_units = Vec::new();
                        let mut server_stamps = Vec::new();
                        let mut resolved_writes = Vec::with_capacity(mutations.len());
                        let mut touched_partitions = Vec::new();
                        for m in mutations {
                            let target_p = &partitions[m.partition_idx as usize];
                            let encoded = m.value.as_ref().map(Row::encode);
                            let (wu, st) = self.apply_raw_row_write_sql(
                                target_p,
                                &m.collection,
                                &m.key,
                                encoded.as_deref(),
                                next_pos,
                                stmts,
                            )?;
                            for u in wu {
                                if !written_units.contains(&u) {
                                    written_units.push(u);
                                }
                            }
                            server_stamps.extend(st);
                            if !touched_partitions.contains(target_p) {
                                touched_partitions.push(target_p.clone());
                            }
                            resolved_writes.push(ResolvedRowWrite {
                                partition: target_p.clone(),
                                collection: m.collection,
                                key: m.key,
                                value: encoded,
                            });
                        }
                        Ok(SqlDecision::accepted(
                            written_units,
                            server_stamps,
                            resolved_writes,
                            touched_partitions,
                        ))
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_raw_row_write_sql(
        &mut self,
        partition: &PartitionId,
        collection: &str,
        key: &str,
        value: Option<&[u8]>,
        next_pos: u64,
        stmts: &mut usize,
    ) -> Result<WriteOutcomeMeta, String> {
        let pk = partition.canonical_key();
        let is_root = matches!(
            partition,
            PartitionId::Root { group, root_id } if group == collection && root_id == key
        );
        let lazy_cfg = self.lazy_config(partition, collection).cloned();
        let mut written_units = Vec::new();
        let mut server_stamps = Vec::new();

        match value {
            Some(bytes) => {
                let row_len = bytes.len() + key.len() + collection.len() + 32;
                let existing_seg: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT segment_index FROM t3_rows
                         WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                        params![pk, collection, key],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                *stmts += 1;

                let seg_i: i64 = if is_root {
                    -1
                } else if let Some(cfg) = lazy_cfg {
                    if let Some(prev) = existing_seg {
                        prev
                    } else {
                        let tail_key = (partition.clone(), collection.to_owned());
                        let mut seg = self.active_segments.get(&tail_key).copied().unwrap_or(0);
                        let (count, cur_bytes) = self
                            .segment_stats
                            .get(&(partition.clone(), collection.to_owned(), seg))
                            .copied()
                            .unwrap_or((0, 0));
                        if count >= cfg.segment_capacity.max(1)
                            || (count > 0 && cur_bytes + row_len > cfg.max_unit_bytes.max(128))
                        {
                            seg += 1;
                            self.active_segments.insert(tail_key, seg);
                        }
                        let st = self
                            .segment_stats
                            .entry((partition.clone(), collection.to_owned(), seg))
                            .or_insert((0, 0));
                        st.0 += 1;
                        st.1 += row_len;
                        seg as i64
                    }
                } else {
                    -1
                };

                self.conn.execute(
                    "DELETE FROM t3_gone WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                    params![pk, collection, key],
                )
                .map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_rows (partition_key, collection, row_key, value, updated_pos, segment_index, is_root)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(partition_key, collection, row_key) DO UPDATE SET
                        value = excluded.value,
                        updated_pos = excluded.updated_pos,
                        segment_index = excluded.segment_index,
                        is_root = excluded.is_root",
                    params![pk, collection, key, bytes, next_pos as i64, seg_i, i64::from(is_root)],
                )
                .map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_change_history (pos, partition_key, collection, row_key, segment_index, is_root, value)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![next_pos as i64, pk, collection, key, seg_i, i64::from(is_root), bytes],
                )
                .map_err(|e| e.to_string())?;
                *stmts += 3;

                let unit = if is_root {
                    self.root_stamp.insert(partition.clone(), next_pos);
                    UnitId::AccountRoots
                } else if seg_i >= 0 {
                    UnitId::Segment {
                        partition: partition.clone(),
                        collection: collection.to_owned(),
                        segment_index: seg_i as u32,
                    }
                } else {
                    UnitId::PartitionEager(partition.clone())
                };
                self.unit_stamp.insert(unit.clone(), next_pos);
                written_units.push(unit);

                // Server-maintained root fields (`latest = max(...)`) inside the same transaction!
                if let PartitionId::Root { group, root_id } = partition
                    && let Some(gs) = self.schema.groups.get(group).cloned()
                {
                    for mf in &gs.maintained_root_fields {
                        if mf.source_collection == collection
                            && let Ok(src_row) = Row::decode(bytes)
                            && let Some(FieldValue::Int(val)) =
                                src_row.fields.get(&mf.source_field_number)
                        {
                            let root_bytes: Option<Vec<u8>> = self
                                .conn
                                .query_row(
                                    "SELECT value FROM t3_rows
                                     WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                                    params![pk, group, root_id],
                                    |r| r.get(0),
                                )
                                .optional()
                                .map_err(|e| e.to_string())?;
                            *stmts += 1;
                            if let Some(rb) = root_bytes {
                                let mut rrow = Row::decode(&rb).unwrap_or_default();
                                let cur = match rrow.fields.get(&mf.root_field_number) {
                                    Some(FieldValue::Int(v)) => *v,
                                    _ => i64::MIN,
                                };
                                let next_v = cur.max(*val);
                                rrow.fields
                                    .insert(mf.root_field_number, FieldValue::Int(next_v));
                                let enc = rrow.encode();
                                self.conn.execute(
                                    "UPDATE t3_rows SET value = ?1, updated_pos = ?2
                                     WHERE partition_key = ?3 AND collection = ?4 AND row_key = ?5",
                                    params![enc.as_slice(), next_pos as i64, pk, group, root_id],
                                )
                                .map_err(|e| e.to_string())?;
                                self.conn.execute(
                                    "INSERT INTO t3_change_history (pos, partition_key, collection, row_key, segment_index, is_root, value)
                                     VALUES (?1, ?2, ?3, ?4, -1, 1, ?5)",
                                    params![next_pos as i64, pk, group, root_id, enc.as_slice()],
                                )
                                .map_err(|e| e.to_string())?;
                                *stmts += 2;
                                if let Some(meta) = self.partitions.get_mut(partition) {
                                    meta.order_key = meta.order_key.max(next_v);
                                }
                                self.root_stamp.insert(partition.clone(), next_pos);
                                self.unit_stamp.insert(UnitId::AccountRoots, next_pos);
                                if !written_units.contains(&UnitId::AccountRoots) {
                                    written_units.push(UnitId::AccountRoots);
                                }
                                server_stamps.push((mf.root_field_number, next_v));
                            }
                        }
                    }
                }
            }
            None => {
                let prev: Option<(i64, bool)> = self
                    .conn
                    .query_row(
                        "SELECT segment_index, is_root FROM t3_rows
                         WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                        params![pk, collection, key],
                        |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?;
                *stmts += 1;
                let (seg_i, was_root) = prev.unwrap_or((-1, is_root));
                self.conn.execute(
                    "DELETE FROM t3_rows WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                    params![pk, collection, key],
                )
                .map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_gone (partition_key, collection, row_key, gone_pos, segment_index, is_root)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(partition_key, collection, row_key) DO UPDATE SET
                        gone_pos = excluded.gone_pos,
                        segment_index = excluded.segment_index,
                        is_root = excluded.is_root",
                    params![pk, collection, key, next_pos as i64, seg_i, i64::from(was_root)],
                )
                .map_err(|e| e.to_string())?;
                self.conn.execute(
                    "INSERT INTO t3_change_history (pos, partition_key, collection, row_key, segment_index, is_root, value)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
                    params![next_pos as i64, pk, collection, key, seg_i, i64::from(was_root)],
                )
                .map_err(|e| e.to_string())?;
                *stmts += 3;

                let unit = if was_root {
                    UnitId::AccountRoots
                } else if seg_i >= 0 {
                    UnitId::Segment {
                        partition: partition.clone(),
                        collection: collection.to_owned(),
                        segment_index: seg_i as u32,
                    }
                } else {
                    UnitId::PartitionEager(partition.clone())
                };
                self.unit_stamp.insert(unit.clone(), next_pos);
                written_units.push(unit);
            }
        }
        Ok((written_units, server_stamps))
    }

    fn query_unit_delta_sql(
        &mut self,
        account_id: &str,
        unit: &UnitId,
        base: u64,
        now_ms: i64,
        directory_deltas: &[DirectoryDelta],
        detached_set: &BTreeSet<PartitionId>,
    ) -> Result<Vec<RowDelta>, String> {
        self.last_reply_sql_queries += 2;
        query_unit_delta_on_conn(
            &self.conn,
            &self.published_snapshot,
            account_id,
            unit,
            base,
            now_ms,
            directory_deltas,
            detached_set,
        )
    }

    fn serve_keyset_transfer_sql(
        &mut self,
        account_id: &str,
        cursor: &TransferCursor,
        page_limit: usize,
        now_ms: i64,
    ) -> Result<StagedPage, String> {
        self.last_reply_sql_queries += 1;
        serve_keyset_transfer_on_conn(
            &self.conn,
            &self.published_snapshot,
            self.position,
            account_id,
            cursor,
            page_limit,
            now_ms,
        )
    }
}

/// Off-writer atomic single-WAL-snapshot read-only sync reply builder (`LLP 5000.007 D3.1`).
///
/// Opens ONE `BEGIN DEFERRED` read transaction on a `SQLITE_OPEN_READ_ONLY` connection, reads
/// `t3_meta.position` inside the snapshot, matches the exact `StampsSnapshot` for that position,
/// and builds the reply with zero writer contention and zero `P7` tear!
pub fn build_reply_from_wal_snapshot(
    ro_conn: &Connection,
    snapshot_lookup: &dyn Fn(u64) -> Option<Arc<StampsSnapshot>>,
    account_id: &str,
    now_ms: i64,
    req: &Tier3SyncRequest,
) -> Result<(u64, Tier3SyncReply), String> {
    ro_conn
        .execute_batch("BEGIN DEFERRED;")
        .map_err(|e| e.to_string())?;
    let res = (|| -> Result<(u64, Tier3SyncReply), String> {
        let (incarnation, snap_pos, durable_pos): (u64, u64, u64) = ro_conn
            .query_row(
                "SELECT incarnation, position, durable_position FROM t3_meta WHERE id = 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? as u64,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, i64>(2)? as u64,
                    ))
                },
            )
            .map_err(|e| e.to_string())?;
        let snap = snapshot_lookup(snap_pos)
            .ok_or_else(|| format!("no published StampsSnapshot for WAL position {snap_pos}"))?;

        if req.incarnation != incarnation {
            return Ok((
                snap_pos,
                Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
                    server_incarnation: incarnation,
                    restored_frontier: 0,
                    restored_chain: genesis_chain(&req.installation, incarnation),
                    preserved_verdicts: Vec::new(),
                }),
            ));
        }
        if req.base > snap_pos {
            return Ok((snap_pos, Tier3SyncReply::Refused(Tier3Refusal::WrongBase)));
        }

        let ihex = hex_encode(&req.installation);
        let inst_row: Option<(String, u64, Vec<u8>, u64, String)> = ro_conn
            .query_row(
                "SELECT account_id, frontier, chain, attached_version, attached_set_json FROM t3_installations
                 WHERE installation_hex = ?1",
                params![ihex],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get::<_, i64>(1)? as u64,
                        r.get(2)?,
                        r.get::<_, i64>(3)? as u64,
                        r.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| e.to_string())?;

        let (frontier, chain, attached_version, stored_attached) = match inst_row {
            Some((acct, f, cb, av, aj)) => {
                if acct != account_id {
                    return Ok((snap_pos, Tier3SyncReply::Refused(Tier3Refusal::Unauthorized)));
                }
                let c: Chain = cb.as_slice().try_into().map_err(|_| "bad chain")?;
                let set: Vec<UnitId> = serde_json::from_str(&aj).unwrap_or_default();
                (f, c, av, set)
            }
            None => (
                0,
                genesis_chain(&req.installation, incarnation),
                0,
                Vec::new(),
            ),
        };
        let effective_attached: Vec<UnitId> = if !req.attached_units.is_empty() {
            req.attached_units.clone()
        } else {
            let stored_digest = attached_units_digest(&stored_attached);
            if req.attached_version != 0
                && (req.attached_version != attached_version || req.attached_digest != stored_digest)
            {
                return Ok((
                    snap_pos,
                    Tier3SyncReply::Refused(Tier3Refusal::AttachedResyncRequired {
                        server_attached_version: attached_version,
                    }),
                ));
            }
            stored_attached
        };

        // Read unacknowledged outcomes (`first_number..=frontier`) strictly from THIS WAL snapshot!
        let mut outcomes = Vec::new();
        if frontier >= req.first_number {
            let mut vstmt = ro_conn
                .prepare_cached(
                    "SELECT number, accepted, reason, position, chain, meta_json FROM t3_verdicts
                     WHERE installation_hex = ?1 AND number >= ?2 AND number <= ?3
                     ORDER BY number ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = vstmt
                .query_map(params![ihex, req.first_number as i64, frontier as i64], |vr| {
                    Ok((
                        vr.get::<_, i64>(0)? as u64,
                        vr.get::<_, i64>(1)? != 0,
                        vr.get::<_, i64>(2)? as u8,
                        vr.get::<_, i64>(3)? as u64,
                        vr.get::<_, Vec<u8>>(4)?,
                        vr.get::<_, String>(5)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (number, accepted, reason_code, position, cb, meta_json) =
                    r.map_err(|e| e.to_string())?;
                let c: Chain = cb.as_slice().try_into().map_err(|_| "bad verdict chain")?;
                let meta = decode_verdict_meta(&meta_json);
                outcomes.push(Tier3Outcome {
                    number,
                    accepted,
                    reason: reason_code,
                    app_reason: meta.app_reason,
                    position,
                    chain: c,
                    written_units: meta.written_units,
                    server_stamps: meta.server_stamps,
                    resolved_writes: meta.resolved_writes,
                });
            }
        }

        // Directory deltas from THIS WAL snapshot.
        let mut directory_deltas = Vec::new();
        if snap.account_dir_stamp.get(account_id).copied().unwrap_or(0) > req.base {
            let mut dstmt = ro_conn
                .prepare_cached(
                    "SELECT payload FROM t3_dir_log WHERE account_id = ?1 AND dir_pos > ?2 ORDER BY seq ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = dstmt
                .query_map(params![account_id, req.base as i64], |r| r.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            for r in rows {
                let json = r.map_err(|e| e.to_string())?;
                directory_deltas
                    .push(serde_json::from_str(&json).map_err(|e| e.to_string())?);
            }
        }

        let behind_map: BTreeMap<&UnitId, u64> =
            req.behind_units.iter().map(|(u, c)| (u, *c)).collect();
        let mut detached_set = BTreeSet::new();
        let mut unit_deltas = Vec::new();
        for unit in &effective_attached {
            if let Some(p) = unit.partition()
                && !snap.can_read(account_id, p, now_ms)
            {
                detached_set.insert(p.clone());
                continue;
            }
            let unit_base = behind_map.get(unit).copied().unwrap_or(req.base);
            if snap.unit_stamp.get(unit).copied().unwrap_or(0) > unit_base {
                let rows = query_unit_delta_on_conn(
                    ro_conn,
                    &snap,
                    account_id,
                    unit,
                    unit_base,
                    now_ms,
                    &directory_deltas,
                    &detached_set,
                )?;
                if !rows.is_empty() {
                    unit_deltas.push(UnitDelta {
                        unit: unit.clone(),
                        cut: snap_pos,
                        rows,
                    });
                }
            }
        }
        let detached_partitions: Vec<PartitionId> = detached_set.into_iter().collect();

        let page_limit = (req.page_rows_limit as usize).max(1);
        let mut staged_pages = Vec::new();
        for cursor in &req.transfers {
            if let Some(p) = cursor.unit.partition()
                && !snap.can_read(account_id, p, now_ms)
            {
                continue;
            }
            staged_pages.push(serve_keyset_transfer_on_conn(
                ro_conn,
                &snap,
                snap_pos,
                account_id,
                cursor,
                page_limit,
                now_ms,
            )?);
        }

        Ok((
            snap_pos,
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation,
                installation: req.installation,
                base: req.base,
                position: snap_pos,
                durable_position: if snap.durability_mode == DurabilityModeFlag::Ephemeral {
                    0
                } else {
                    durable_pos
                },
                durability_mode: snap.durability_mode,
                frontier,
                chain,
                attached_version,
                attached_digest: attached_units_digest(&effective_attached),
                outcomes,
                directory_deltas,
                detached_partitions,
                unit_deltas,
                staged_pages,
                deferred_units: Vec::new(),
            }),
        ))
    })();
    let _ = ro_conn.execute_batch("COMMIT;");
    res
}

#[allow(clippy::too_many_arguments)]
fn query_unit_delta_on_conn(
    conn: &Connection,
    snap: &StampsSnapshot,
    account_id: &str,
    unit: &UnitId,
    base: u64,
    now_ms: i64,
    directory_deltas: &[DirectoryDelta],
    detached_set: &BTreeSet<PartitionId>,
) -> Result<Vec<RowDelta>, String> {
    let mut by_key: BTreeMap<(String, String), Option<Vec<u8>>> = BTreeMap::new();
    match unit {
        UnitId::AccountRoots => {
            let mut rstmt = conn
                .prepare_cached(
                    "SELECT partition_key, collection, row_key, value FROM t3_rows
                     WHERE is_root = 1 AND updated_pos > ?1",
                )
                .map_err(|e| e.to_string())?;
            let rows = rstmt
                .query_map(params![base as i64], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (pk, c, k, v) = r.map_err(|e| e.to_string())?;
                let pid = PartitionId::parse_canonical(&pk)?;
                if snap.can_read(account_id, &pid, now_ms) {
                    by_key.insert((c, k), Some(v));
                }
            }
            if let Some(acct_parts) = snap.memberships_by_account.get(account_id) {
                for p in acct_parts.keys() {
                    if let PartitionId::Root { group, root_id } = p
                        && let Some(meta) = snap.partitions.get(p)
                        && meta.deleted_at_pos.is_some_and(|dp| dp > base)
                    {
                        by_key.insert((group.clone(), root_id.clone()), None);
                    }
                }
            }
            let effective_dds: Vec<DirectoryDelta> = {
                let mut dstmt = conn
                    .prepare_cached(
                        "SELECT payload FROM t3_dir_log
                         WHERE account_id = ?1 AND dir_pos > ?2
                         ORDER BY seq ASC",
                    )
                    .map_err(|e| e.to_string())?;
                let drows = dstmt
                    .query_map(params![account_id, base as i64], |r| r.get::<_, String>(0))
                    .map_err(|e| e.to_string())?;
                let mut out = Vec::new();
                for dr in drows {
                    let json = dr.map_err(|e| e.to_string())?;
                    out.push(serde_json::from_str::<DirectoryDelta>(&json).map_err(|e| e.to_string())?);
                }
                if out.is_empty() && !directory_deltas.is_empty() {
                    directory_deltas.to_vec()
                } else {
                    out
                }
            };
            for dd in &effective_dds {
                for desc in snap.expand_through_descendants(&dd.partition) {
                    if let PartitionId::Root { group, root_id } = desc {
                        let pid = PartitionId::Root {
                            group: group.clone(),
                            root_id: root_id.clone(),
                        };
                        if dd.attached {
                            if snap.can_read(account_id, &pid, now_ms) {
                                let pk = pid.canonical_key();
                                let val: Option<Vec<u8>> = conn
                                    .query_row(
                                        "SELECT value FROM t3_rows
                                         WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                                        params![pk, group, root_id],
                                        |r| r.get(0),
                                    )
                                    .optional()
                                    .map_err(|e| e.to_string())?;
                                if let Some(v) = val {
                                    by_key.insert((group, root_id), Some(v));
                                }
                            }
                        } else if !snap.can_read(account_id, &pid, now_ms) {
                            by_key.insert((group, root_id), None);
                        }
                    }
                }
            }
            for p in detached_set {
                for desc in snap.expand_through_descendants(p) {
                    if let PartitionId::Root { group, root_id } = desc
                        && !snap.can_read(
                            account_id,
                            &PartitionId::Root {
                                group: group.clone(),
                                root_id: root_id.clone(),
                            },
                            now_ms,
                        )
                    {
                        by_key.insert((group, root_id), None);
                    }
                }
            }
        }
        UnitId::PartitionEager(p) => {
            let pk = p.canonical_key();
            let mut rstmt = conn
                .prepare_cached(
                    "SELECT collection, row_key, value FROM t3_rows
                     WHERE partition_key = ?1 AND is_root = 0 AND segment_index = -1 AND updated_pos > ?2",
                )
                .map_err(|e| e.to_string())?;
            let rows = rstmt
                .query_map(params![pk, base as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (c, k, v) = r.map_err(|e| e.to_string())?;
                by_key.insert((c, k), Some(v));
            }
            let mut gstmt = conn
                .prepare_cached(
                    "SELECT collection, row_key FROM t3_gone
                     WHERE partition_key = ?1 AND is_root = 0 AND segment_index = -1 AND gone_pos > ?2",
                )
                .map_err(|e| e.to_string())?;
            let grows = gstmt
                .query_map(params![pk, base as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            for r in grows {
                let (c, k) = r.map_err(|e| e.to_string())?;
                by_key.entry((c, k)).or_insert(None);
            }
        }
        UnitId::Segment {
            partition,
            collection,
            segment_index,
        } => {
            let pk = partition.canonical_key();
            let seg_i = *segment_index as i64;
            let mut rstmt = conn
                .prepare_cached(
                    "SELECT collection, row_key, value FROM t3_rows
                     WHERE partition_key = ?1 AND is_root = 0 AND segment_index = ?2
                       AND collection = ?3 AND updated_pos > ?4",
                )
                .map_err(|e| e.to_string())?;
            let rows = rstmt
                .query_map(params![pk, seg_i, collection, base as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (c, k, v) = r.map_err(|e| e.to_string())?;
                by_key.insert((c, k), Some(v));
            }
            let mut gstmt = conn
                .prepare_cached(
                    "SELECT collection, row_key FROM t3_gone
                     WHERE partition_key = ?1 AND is_root = 0 AND segment_index = ?2
                       AND collection = ?3 AND gone_pos > ?4",
                )
                .map_err(|e| e.to_string())?;
            let grows = gstmt
                .query_map(params![pk, seg_i, collection, base as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| e.to_string())?;
            for r in grows {
                let (c, k) = r.map_err(|e| e.to_string())?;
                by_key.entry((c, k)).or_insert(None);
            }
        }
    }
    Ok(by_key
        .into_iter()
        .map(|((collection, key), value)| RowDelta {
            collection,
            key,
            value,
        })
        .collect())
}

fn query_unit_rows_up_to_on_conn(
    conn: &Connection,
    snap: &StampsSnapshot,
    account_id: &str,
    unit: &UnitId,
    max_pos: u64,
    now_ms: i64,
) -> Result<Vec<(String, String, Vec<u8>)>, String> {
    let mut out = Vec::new();
    let max_i = max_pos as i64;
    match unit {
        UnitId::AccountRoots => {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT partition_key, collection, row_key, value FROM t3_rows
                     WHERE is_root = 1 AND updated_pos <= ?1 ORDER BY collection ASC, row_key ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![max_i], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                let (pk, c, k, v) = r.map_err(|e| e.to_string())?;
                let pid = PartitionId::parse_canonical(&pk)?;
                if snap.can_read(account_id, &pid, now_ms) {
                    out.push((c, k, v));
                }
            }
        }
        UnitId::PartitionEager(p) => {
            let pk = p.canonical_key();
            let mut stmt = conn
                .prepare_cached(
                    "SELECT collection, row_key, value FROM t3_rows
                     WHERE partition_key = ?1 AND is_root = 0 AND segment_index = -1
                       AND updated_pos <= ?2
                     ORDER BY collection ASC, row_key ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![pk, max_i], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
        }
        UnitId::Segment {
            partition,
            collection,
            segment_index,
        } => {
            let pk = partition.canonical_key();
            let mut stmt = conn
                .prepare_cached(
                    "SELECT collection, row_key, value FROM t3_rows
                     WHERE partition_key = ?1 AND is_root = 0 AND segment_index = ?2
                       AND collection = ?3 AND updated_pos <= ?4
                     ORDER BY collection ASC, row_key ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![pk, *segment_index as i64, collection, max_i], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?))
                })
                .map_err(|e| e.to_string())?;
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
        }
    }
    Ok(out)
}

fn serve_keyset_transfer_on_conn(
    conn: &Connection,
    snap: &StampsSnapshot,
    current_pos: u64,
    account_id: &str,
    cursor: &TransferCursor,
    page_limit: usize,
    now_ms: i64,
) -> Result<StagedPage, String> {
    match cursor.phase {
        TransferPhase::Scan => {
            let all_rows = query_unit_rows_up_to_on_conn(
                conn,
                snap,
                account_id,
                &cursor.unit,
                cursor.start_pos,
                now_ms,
            )?;
            let total_pages = all_rows.len().div_ceil(page_limit).max(1) as u32;
            let remaining: Vec<(String, String, Vec<u8>)> = all_rows
                .into_iter()
                .filter(|(c, k, _)| match (&cursor.last_collection, &cursor.last_key) {
                    (Some(lc), Some(lk)) => (c.as_str(), k.as_str()) > (lc.as_str(), lk.as_str()),
                    _ => true,
                })
                .collect();

            if cursor.last_key.is_none() && remaining.len() <= page_limit {
                return Ok(StagedPage {
                    unit: cursor.unit.clone(),
                    target_cut: current_pos,
                    page_index: 0,
                    total_pages: 1,
                    rows: remaining,
                    tombstones: Vec::new(),
                    next_cursor: None,
                    restart_required: false,
                    publish: true,
                });
            }

            let take_n = remaining.len().min(page_limit);
            let has_more = remaining.len() > take_n;
            let page_rows: Vec<(String, String, Vec<u8>)> =
                remaining.into_iter().take(take_n).collect();
            let last_pair = page_rows.last().map(|(c, k, _)| (c.clone(), k.clone()));

            if has_more {
                let next_cursor = TransferCursor {
                    unit: cursor.unit.clone(),
                    start_pos: cursor.start_pos,
                    catchup_end_pos: None,
                    last_collection: last_pair.as_ref().map(|(c, _)| c.clone()),
                    last_key: last_pair.map(|(_, k)| k),
                    last_catchup_pos: cursor.start_pos,
                    phase: TransferPhase::Scan,
                };
                Ok(StagedPage {
                    unit: cursor.unit.clone(),
                    target_cut: cursor.start_pos,
                    page_index: 0,
                    total_pages,
                    rows: page_rows,
                    tombstones: Vec::new(),
                    next_cursor: Some(next_cursor),
                    restart_required: false,
                    publish: false,
                })
            } else if current_pos == cursor.start_pos {
                Ok(StagedPage {
                    unit: cursor.unit.clone(),
                    target_cut: cursor.start_pos,
                    page_index: total_pages.saturating_sub(1),
                    total_pages,
                    rows: page_rows,
                    tombstones: Vec::new(),
                    next_cursor: None,
                    restart_required: false,
                    publish: true,
                })
            } else {
                let next_cursor = TransferCursor {
                    unit: cursor.unit.clone(),
                    start_pos: cursor.start_pos,
                    catchup_end_pos: Some(current_pos),
                    last_collection: None,
                    last_key: None,
                    last_catchup_pos: cursor.start_pos,
                    phase: TransferPhase::Catchup,
                };
                Ok(StagedPage {
                    unit: cursor.unit.clone(),
                    target_cut: current_pos,
                    page_index: total_pages.saturating_sub(1),
                    total_pages: total_pages + 1,
                    rows: page_rows,
                    tombstones: Vec::new(),
                    next_cursor: Some(next_cursor),
                    restart_required: false,
                    publish: false,
                })
            }
        }
        TransferPhase::Catchup => {
            let end_pos = cursor.catchup_end_pos.unwrap_or(current_pos);
            // Collapse `t3_change_history` strictly within `(start_pos, end_pos]` keeping the
            // latest state per `(collection, row_key)` at `<= end_pos` (identical to Reference snapshot!).
            let mut latest_by_key: LatestChangeMap = BTreeMap::new();
            match &cursor.unit {
                UnitId::AccountRoots => {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT pos, partition_key, collection, row_key, value FROM t3_change_history
                             WHERE is_root = 1 AND pos > ?1 AND pos <= ?2 ORDER BY seq ASC",
                        )
                        .map_err(|e| e.to_string())?;
                    let rows = stmt
                        .query_map(params![cursor.start_pos as i64, end_pos as i64], |r| {
                            Ok((
                                r.get::<_, i64>(0)? as u64,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, Option<Vec<u8>>>(4)?,
                            ))
                        })
                        .map_err(|e| e.to_string())?;
                    for r in rows {
                        let (pos, pk, c, k, val) = r.map_err(|e| e.to_string())?;
                        let pid = PartitionId::parse_canonical(&pk)?;
                        if val.is_none() || snap.can_read(account_id, &pid, now_ms) {
                            latest_by_key.insert((c, k), (pos, val));
                        }
                    }
                }
                UnitId::PartitionEager(p) => {
                    let pk = p.canonical_key();
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT pos, collection, row_key, value FROM t3_change_history
                             WHERE partition_key = ?1 AND is_root = 0 AND segment_index = -1
                               AND pos > ?2 AND pos <= ?3 ORDER BY seq ASC",
                        )
                        .map_err(|e| e.to_string())?;
                    let rows = stmt
                        .query_map(params![pk, cursor.start_pos as i64, end_pos as i64], |r| {
                            Ok((
                                r.get::<_, i64>(0)? as u64,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, Option<Vec<u8>>>(3)?,
                            ))
                        })
                        .map_err(|e| e.to_string())?;
                    for r in rows {
                        let (pos, c, k, val) = r.map_err(|e| e.to_string())?;
                        latest_by_key.insert((c, k), (pos, val));
                    }
                }
                UnitId::Segment {
                    partition,
                    collection,
                    segment_index,
                } => {
                    let pk = partition.canonical_key();
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT pos, collection, row_key, value FROM t3_change_history
                             WHERE partition_key = ?1 AND is_root = 0 AND segment_index = ?2
                               AND collection = ?3 AND pos > ?4 AND pos <= ?5 ORDER BY seq ASC",
                        )
                        .map_err(|e| e.to_string())?;
                    let rows = stmt
                        .query_map(
                            params![
                                pk,
                                *segment_index as i64,
                                collection,
                                cursor.start_pos as i64,
                                end_pos as i64
                            ],
                            |r| {
                                Ok((
                                    r.get::<_, i64>(0)? as u64,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    r.get::<_, Option<Vec<u8>>>(3)?,
                                ))
                            },
                        )
                        .map_err(|e| e.to_string())?;
                    for r in rows {
                        let (pos, c, k, val) = r.map_err(|e| e.to_string())?;
                        latest_by_key.insert((c, k), (pos, val));
                    }
                }
            }

            let mut changes: Vec<(u64, String, String, Option<Vec<u8>>)> = latest_by_key
                .into_iter()
                .map(|((c, k), (pos, val))| (pos, c, k, val))
                .collect();
            changes.sort_by(|a, b| (a.0, &a.1, &a.2).cmp(&(b.0, &b.1, &b.2)));

            let filtered: Vec<_> = changes
                .into_iter()
                .filter(|(pos, c, k, _)| match (&cursor.last_collection, &cursor.last_key) {
                    (Some(lc), Some(lk)) => {
                        (*pos, c.as_str(), k.as_str())
                            > (cursor.last_catchup_pos, lc.as_str(), lk.as_str())
                    }
                    _ => *pos > cursor.last_catchup_pos,
                })
                .collect();

            let take_n = filtered.len().min(page_limit);
            let has_more = filtered.len() > take_n;
            let mut page_rows = Vec::new();
            let mut tombstones = Vec::new();
            let mut last_triple = None;
            for (pos, c, k, val) in filtered.into_iter().take(take_n) {
                last_triple = Some((pos, c.clone(), k.clone()));
                match val {
                    Some(v) => page_rows.push((c, k, v)),
                    None => tombstones.push((c, k)),
                }
            }
            let next_cursor = if has_more {
                let (lp, lc, lk) = last_triple.unwrap();
                Some(TransferCursor {
                    unit: cursor.unit.clone(),
                    start_pos: cursor.start_pos,
                    catchup_end_pos: Some(end_pos),
                    last_collection: Some(lc),
                    last_key: Some(lk),
                    last_catchup_pos: lp,
                    phase: TransferPhase::Catchup,
                })
            } else {
                None
            };
            Ok(StagedPage {
                unit: cursor.unit.clone(),
                target_cut: end_pos,
                page_index: 0,
                total_pages: 1,
                rows: page_rows,
                tombstones,
                next_cursor,
                restart_required: false,
                publish: !has_more,
            })
        }
    }
}
