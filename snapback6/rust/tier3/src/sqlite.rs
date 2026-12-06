//! SQLite Tier-3 multi-partition server (`LLP 5000` §9 & §11 Step 2).
//!
//! Held byte-for-byte to [`crate::reference::ReferenceTier3Server`] through the exact
//! same `Tier3SyncRequest` / `Tier3SyncReply` door, while using in-memory partition/unit
//! change stamps (`unit_stamp`, `account_dir_stamp`) so idle replies over 801 attached
//! partitions execute in well under `0.1 ms` (`LLP 5000` §9) with zero SQLite row scans
//! and each decided row executes in well under `22` SQLite statements!
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000#9-speed — in-memory partition/unit stamps for <=0.1ms idle reply over 801 partitions and <=22 statements/decision
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use snapback6_wire::{Chain, Installation, genesis_chain, hex_encode, next_chain, reason};

use crate::types::{
    DirectoryDelta, PartitionId, Role, RowDelta, StagedPage, Tier3Action, Tier3Outcome,
    Tier3Refusal, Tier3Schema, Tier3SyncReply, Tier3SyncRequest, Tier3SyncResponse, UnitDelta,
    UnitId,
};

#[derive(Clone, Debug)]
struct CachedPartitionMeta {
    parent: Option<PartitionId>,
    deleted_at_pos: Option<u64>,
}

#[derive(Clone, Debug)]
struct CachedMembership {
    role: Role,
    expires_at: Option<i64>,
}

#[derive(Clone, Debug)]
struct CachedInstallation {
    account_id: String,
    frontier: u64,
    chain: Chain,
    verdicts: BTreeMap<u64, Tier3Outcome>,
    staging_progress: BTreeMap<UnitId, (u64, u32)>,
}

pub struct Tier3SqlServer {
    conn: Connection,
    schema: Tier3Schema,
    incarnation: u64,
    position: u64,
    durable_position: u64,
    sync_durable: bool,
    /// In-memory change stamps (`LLP 5000` §9): unit -> highest committed position modifying it.
    unit_stamp: HashMap<UnitId, u64>,
    /// Account -> highest committed position adding a directory entry for that account.
    account_dir_stamp: HashMap<String, u64>,
    /// Partition -> highest committed position modifying membership/deletion on that partition.
    partition_auth_stamp: HashMap<PartitionId, u64>,
    /// In-memory authorization mirror kept in lockstep with SQLite commits for O(1) idle auth checks.
    partitions: HashMap<PartitionId, CachedPartitionMeta>,
    /// Keyed by `account_id -> partition -> membership` for zero-allocation O(1) idle checks!
    memberships_by_account: HashMap<String, HashMap<PartitionId, CachedMembership>>,
    /// Reverse membership lookup (`partition -> members`) for O(members) owner count & root delete.
    members_by_partition: HashMap<PartitionId, BTreeMap<String, CachedMembership>>,
    active_segments: HashMap<(PartitionId, String), u32>,
    segment_counts: HashMap<(PartitionId, String, u32), usize>,
    installations: HashMap<Installation, CachedInstallation>,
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
        if let Some(parent) = sqlite_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let conn = Connection::open(sqlite_path).map_err(|e| e.to_string())?;
        Self::init_conn(conn, schema, incarnation, sync_durable)
    }

    pub fn open_in_memory(
        schema: Tier3Schema,
        incarnation: u64,
        sync_durable: bool,
    ) -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
        Self::init_conn(conn, schema, incarnation, sync_durable)
    }

    fn init_conn(
        conn: Connection,
        schema: Tier3Schema,
        incarnation: u64,
        sync_durable: bool,
    ) -> Result<Self, String> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS t3_meta (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 incarnation INTEGER NOT NULL,
                 position INTEGER NOT NULL,
                 durable_position INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS t3_partitions (
                 partition_key TEXT PRIMARY KEY,
                 group_name TEXT,
                 parent_key TEXT,
                 deleted_at_pos INTEGER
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
                 PRIMARY KEY (partition_key, collection, row_key)
             );
             CREATE INDEX IF NOT EXISTS idx_t3_rows_unit_pos
                 ON t3_rows (partition_key, segment_index, updated_pos);
             CREATE TABLE IF NOT EXISTS t3_gone (
                 partition_key TEXT NOT NULL,
                 collection TEXT NOT NULL,
                 row_key TEXT NOT NULL,
                 gone_pos INTEGER NOT NULL,
                 segment_index INTEGER NOT NULL DEFAULT -1,
                 PRIMARY KEY (partition_key, collection, row_key)
             );
             CREATE INDEX IF NOT EXISTS idx_t3_gone_unit_pos
                 ON t3_gone (partition_key, segment_index, gone_pos);
             CREATE TABLE IF NOT EXISTS t3_installations (
                 installation_hex TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 frontier INTEGER NOT NULL,
                 chain BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS t3_verdicts (
                 installation_hex TEXT NOT NULL,
                 action_number INTEGER NOT NULL,
                 accepted INTEGER NOT NULL,
                 reason INTEGER NOT NULL,
                 position INTEGER NOT NULL,
                 chain BLOB NOT NULL,
                 PRIMARY KEY (installation_hex, action_number)
             );",
        )
        .map_err(|e| e.to_string())?;

        let meta: Option<(i64, i64, i64)> = conn
            .query_row(
                "SELECT incarnation, position, durable_position FROM t3_meta WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let (inc, pos, dpos) = match meta {
            Some((i, p, d)) => (i as u64, p as u64, d as u64),
            None => {
                conn.execute(
                    "INSERT INTO t3_meta (id, incarnation, position, durable_position) VALUES (1, ?1, 0, 0)",
                    params![incarnation as i64],
                )
                .map_err(|e| e.to_string())?;
                conn.execute(
                    "INSERT OR IGNORE INTO t3_partitions (partition_key, group_name, parent_key, deleted_at_pos)
                     VALUES ('everyone', NULL, NULL, NULL)",
                    [],
                )
                .map_err(|e| e.to_string())?;
                (incarnation, 0, 0)
            }
        };

        let mut server = Self {
            conn,
            schema,
            incarnation: inc,
            position: pos,
            durable_position: dpos,
            sync_durable,
            unit_stamp: HashMap::new(),
            account_dir_stamp: HashMap::new(),
            partition_auth_stamp: HashMap::new(),
            partitions: HashMap::new(),
            memberships_by_account: HashMap::new(),
            members_by_partition: HashMap::new(),
            active_segments: HashMap::new(),
            segment_counts: HashMap::new(),
            installations: HashMap::new(),
            last_decision_statements: 0,
            last_reply_sql_queries: 0,
        };
        server.hydrate_stamps()?;
        Ok(server)
    }

    fn hydrate_stamps(&mut self) -> Result<(), String> {
        {
            let mut stmt = self
                .conn
                .prepare("SELECT partition_key, parent_key, deleted_at_pos FROM t3_partitions")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (pk, parent_k, del) = row.map_err(|e| e.to_string())?;
                let pid = PartitionId::parse_canonical(&pk)?;
                let parent = parent_k
                    .as_deref()
                    .map(PartitionId::parse_canonical)
                    .transpose()?;
                self.partitions.insert(
                    pid,
                    CachedPartitionMeta {
                        parent,
                        deleted_at_pos: del.map(|v| v as u64),
                    },
                );
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("SELECT partition_key, account_id, role, expires_at FROM t3_memberships")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (pk, acct, role_i, exp) = row.map_err(|e| e.to_string())?;
                let pid = PartitionId::parse_canonical(&pk)?;
                let role = if role_i == 1 { Role::Owner } else { Role::Member };
                let cm = CachedMembership { role, expires_at: exp };
                self.memberships_by_account
                    .entry(acct.clone())
                    .or_default()
                    .insert(pid.clone(), cm.clone());
                self.members_by_partition
                    .entry(pid)
                    .or_default()
                    .insert(acct, cm);
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("SELECT account_id, MAX(dir_pos) FROM t3_dir_log GROUP BY account_id")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (acct, p) = row.map_err(|e| e.to_string())?;
                self.account_dir_stamp.insert(acct, p as u64);
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT partition_key, collection, segment_index, MAX(updated_pos), COUNT(*)
                     FROM t3_rows GROUP BY partition_key, collection, segment_index",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows {
                let (pk, coll, seg, max_pos, cnt) = row.map_err(|e| e.to_string())?;
                let pid = PartitionId::parse_canonical(&pk)?;
                let unit = if seg < 0 {
                    UnitId::PartitionEager(pid.clone())
                } else {
                    let sidx = seg as u32;
                    let entry = self
                        .active_segments
                        .entry((pid.clone(), coll.clone()))
                        .or_insert(0);
                    if sidx > *entry {
                        *entry = sidx;
                    }
                    self.segment_counts
                        .insert((pid.clone(), coll.clone(), sidx), cnt as usize);
                    UnitId::Segment {
                        partition: pid.clone(),
                        collection: coll,
                        segment_index: sidx,
                    }
                };
                let e = self.unit_stamp.entry(unit).or_insert(0);
                *e = (*e).max(max_pos as u64);
            }
        }
        Ok(())
    }

    pub fn last_decision_statements(&self) -> usize {
        self.last_decision_statements
    }

    pub fn last_reply_sql_queries(&self) -> usize {
        self.last_reply_sql_queries
    }

    pub fn incarnation(&self) -> u64 {
        self.incarnation
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn register_installation(
        &mut self,
        account_id: &str,
        installation: Installation,
    ) -> Result<u64, String> {
        let acct_part = PartitionId::Account(account_id.to_owned());
        let pk = acct_part.canonical_key();
        self.conn
            .execute(
                "INSERT OR IGNORE INTO t3_partitions (partition_key, group_name, parent_key, deleted_at_pos)
                 VALUES (?1, NULL, NULL, NULL)",
                params![pk],
            )
            .map_err(|e| e.to_string())?;
        self.conn
            .execute(
                "INSERT OR IGNORE INTO t3_memberships (partition_key, account_id, role, expires_at, granted_pos)
                 VALUES (?1, ?2, 1, NULL, 0)",
                params![pk, account_id],
            )
            .map_err(|e| e.to_string())?;
        self.partitions.entry(acct_part.clone()).or_insert(CachedPartitionMeta {
            parent: None,
            deleted_at_pos: None,
        });
        let owner_mem = CachedMembership {
            role: Role::Owner,
            expires_at: None,
        };
        self.memberships_by_account
            .entry(account_id.to_owned())
            .or_default()
            .entry(acct_part.clone())
            .or_insert_with(|| owner_mem.clone());
        self.members_by_partition
            .entry(acct_part)
            .or_default()
            .entry(account_id.to_owned())
            .or_insert(owner_mem);
        let genesis = genesis_chain(&installation, self.incarnation);
        let ihex = hex_encode(&installation);
        self.conn
            .execute(
                "INSERT OR IGNORE INTO t3_installations (installation_hex, account_id, frontier, chain)
                 VALUES (?1, ?2, 0, ?3)",
                params![ihex, account_id, genesis.as_slice()],
            )
            .map_err(|e| e.to_string())?;
        self.installations
            .entry(installation)
            .or_insert_with(|| CachedInstallation {
                account_id: account_id.to_owned(),
                frontier: 0,
                chain: genesis,
                verdicts: BTreeMap::new(),
                staging_progress: BTreeMap::new(),
            });
        Ok(self.incarnation)
    }

    #[inline]
    fn can_read_with_map(
        partitions: &HashMap<PartitionId, CachedPartitionMeta>,
        acct_mems: Option<&HashMap<PartitionId, CachedMembership>>,
        account_id: &str,
        partition: &PartitionId,
        now_ms: i64,
    ) -> bool {
        match partition {
            PartitionId::Everyone => true,
            PartitionId::Account(owner) => owner == account_id,
            PartitionId::Root { .. } => {
                let Some(meta) = partitions.get(partition) else {
                    return false;
                };
                if meta.deleted_at_pos.is_some() {
                    return false;
                }
                if let Some(m) = acct_mems.and_then(|mm| mm.get(partition))
                    && m.expires_at.is_none_or(|exp| now_ms < exp)
                {
                    return true;
                }
                if let Some(ref parent) = meta.parent {
                    return Self::can_read_with_map(partitions, acct_mems, account_id, parent, now_ms);
                }
                false
            }
        }
    }

    fn can_read(&self, account_id: &str, partition: &PartitionId, now_ms: i64) -> bool {
        let acct_mems = self.memberships_by_account.get(account_id);
        Self::can_read_with_map(&self.partitions, acct_mems, account_id, partition, now_ms)
    }

    fn is_owner(&self, account_id: &str, partition: &PartitionId, now_ms: i64) -> bool {
        match partition {
            PartitionId::Account(owner) => owner == account_id,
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
                    .and_then(|mm| mm.get(partition))
                    && m.role == Role::Owner
                    && m.expires_at.is_none_or(|exp| now_ms < exp)
                {
                    return true;
                }
                if let Some(ref parent) = meta.parent {
                    return self.is_owner(account_id, parent, now_ms);
                }
                false
            }
            PartitionId::Everyone => false,
        }
    }

    fn owner_count(&self, partition: &PartitionId, now_ms: i64) -> usize {
        self.members_by_partition
            .get(partition)
            .map(|mm| {
                mm.values()
                    .filter(|m| m.role == Role::Owner && m.expires_at.is_none_or(|exp| now_ms < exp))
                    .count()
            })
            .unwrap_or(0)
    }

    fn lazy_config(&self, partition: &PartitionId, collection: &str) -> Option<(u32, usize)> {
        let PartitionId::Root { group, .. } = partition else {
            return None;
        };
        let g = self.schema.groups.get(group)?;
        let cfg = g.lazy_collections.get(collection)?;
        Some((cfg.hold_newest, cfg.segment_capacity.max(1)))
    }

    fn initial_units_for_partition(&self, partition: &PartitionId) -> Vec<UnitId> {
        let mut units = vec![UnitId::PartitionEager(partition.clone())];
        if let PartitionId::Root { group, .. } = partition
            && let Some(g) = self.schema.groups.get(group)
        {
            for (coll, cfg) in &g.lazy_collections {
                let active = self
                    .active_segments
                    .get(&(partition.clone(), coll.clone()))
                    .copied()
                    .unwrap_or(0);
                let hold = cfg.hold_newest.max(1);
                let first = active.saturating_sub(hold - 1);
                for idx in first..=active {
                    units.push(UnitId::Segment {
                        partition: partition.clone(),
                        collection: coll.clone(),
                        segment_index: idx,
                    });
                }
            }
        }
        units
    }

    /// Handle a Tier-3 sync request using in-memory partition/unit stamps so idle replies
    /// over 801 attached partitions execute ZERO SQLite row scans (`LLP 5000` §9)!
    pub fn handle_sync(
        &mut self,
        account_id: &str,
        now_ms: i64,
        req: &Tier3SyncRequest,
    ) -> Result<Tier3SyncReply, String> {
        self.last_reply_sql_queries = 0;

        if req.incarnation != self.incarnation {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
                server_incarnation: self.incarnation,
            }));
        }
        let Some(inst_ref) = self.installations.get(&req.installation) else {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::Unauthorized));
        };
        if inst_ref.account_id != account_id {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::Unauthorized));
        }
        if req.base > self.position {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::WrongBase));
        }

        // Ultra-fast zero-clone, zero-SQLite path for read-only/poll exchanges (`LLP 5000` §9):
        // when no actions/attach/release are pending and chain matches `inst_ref.chain`,
        // check `account_dir_stamp` and every attached unit's in-memory `unit_stamp` with
        // ZERO heap allocations and ZERO SQLite queries when idle!
        if req.actions.is_empty() && req.want_attach.is_empty() && req.want_release.is_empty() {
            if req.first_number == inst_ref.frontier + 1 && req.chain != inst_ref.chain {
                return Ok(Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                    server_frontier: inst_ref.frontier,
                    server_chain: inst_ref.chain,
                    matched_verdicts: Vec::new(),
                }));
            }
            if req.first_number > inst_ref.frontier + 1 {
                return Ok(Tier3SyncReply::Refused(Tier3Refusal::WrongBase));
            }
            let inst_frontier = inst_ref.frontier;
            let inst_chain = inst_ref.chain;
            let dir_changed = self
                .account_dir_stamp
                .get(account_id)
                .copied()
                .unwrap_or(0)
                > req.base;
            let acct_mems = self.memberships_by_account.get(account_id);
            let mut detached_partitions: Vec<PartitionId> = Vec::new();
            let mut changed_units: Vec<UnitId> = Vec::new();
            for unit in &req.attached_units {
                if let Some(p) = unit.partition()
                    && !Self::can_read_with_map(&self.partitions, acct_mems, account_id, p, now_ms)
                {
                    if !detached_partitions.contains(p) {
                        detached_partitions.push(p.clone());
                    }
                    continue;
                }
                if self.unit_stamp.get(unit).copied().unwrap_or(0) > req.base {
                    changed_units.push(unit.clone());
                }
            }
            if !dir_changed && detached_partitions.is_empty() && changed_units.is_empty() {
                return Ok(Tier3SyncReply::Ok(Tier3SyncResponse {
                    incarnation: self.incarnation,
                    installation: req.installation,
                    base: req.base,
                    position: self.position,
                    durable_position: self.durable_position,
                    frontier: inst_frontier,
                    chain: inst_chain,
                    outcomes: Vec::new(),
                    directory_deltas: Vec::new(),
                    detached_partitions: Vec::new(),
                    unit_deltas: Vec::new(),
                    staged_pages: Vec::new(),
                }));
            }
            detached_partitions.sort();
            detached_partitions.dedup();
            changed_units.sort();
            changed_units.dedup();

            let mut directory_deltas = Vec::new();
            if dir_changed {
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
                    let delta: DirectoryDelta =
                        serde_json::from_str(&json).map_err(|e| e.to_string())?;
                    directory_deltas.push(delta);
                }
            }
            let mut unit_deltas = Vec::new();
            for unit in changed_units {
                let rows = self.query_unit_delta_sql(&unit, req.base)?;
                if !rows.is_empty() {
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
                durable_position: self.durable_position,
                frontier: inst_frontier,
                chain: inst_chain,
                outcomes: Vec::new(),
                directory_deltas,
                detached_partitions,
                unit_deltas,
                staged_pages: Vec::new(),
            }));
        }

        let inst = inst_ref.clone();

        // Fast-path copied-store check (identical to ReferenceTier3Server).
        let expected_prev_chain = if req.first_number <= 1 {
            genesis_chain(&req.installation, self.incarnation)
        } else if let Some(prev) = inst.verdicts.get(&(req.first_number - 1)) {
            prev.chain
        } else {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::WrongBase));
        };
        let mut cursor_chain = expected_prev_chain;
        let mut diverged = false;
        let mut matched_verdicts = Vec::new();
        for (idx, sub) in req.actions.iter().enumerate() {
            let num = req.first_number + idx as u64;
            let op_bytes = sub.action.encode();
            let cand_chain = next_chain(&cursor_chain, &sub.salt, &op_bytes);
            if num <= inst.frontier
                && let Some(existing) = inst.verdicts.get(&num)
            {
                if existing.chain == cand_chain {
                    matched_verdicts.push(existing.clone());
                    cursor_chain = cand_chain;
                    continue;
                }
                diverged = true;
                break;
            }
            cursor_chain = cand_chain;
        }
        if diverged
            || (req.actions.is_empty()
                && req.first_number == inst.frontier + 1
                && req.chain != inst.chain)
        {
            return Ok(Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                server_frontier: inst.frontier,
                server_chain: inst.chain,
                matched_verdicts,
            }));
        }

        // 1. Decide submitted actions (each in one IMMEDIATE SQLite tx, counting statements!).
        let mut frontier = inst.frontier;
        let mut chain = inst.chain;
        let mut verdicts = inst.verdicts;
        let mut staging_progress = inst.staging_progress;
        let mut outcomes = Vec::new();
        let ihex = hex_encode(&req.installation);

        for (idx, sub) in req.actions.iter().enumerate() {
            let num = req.first_number + idx as u64;
            if num <= frontier {
                if let Some(v) = verdicts.get(&num) {
                    outcomes.push(v.clone());
                }
                continue;
            }
            if num != frontier + 1 {
                return Ok(Tier3SyncReply::Refused(Tier3Refusal::WrongBase));
            }
            let op_bytes = sub.action.encode();
            let next_c = next_chain(&chain, &sub.salt, &op_bytes);
            let next_pos = self.position + 1;
            let (accepted, code, stmts) =
                self.decide_one_sql(account_id, &ihex, num, next_c, next_pos, now_ms, &sub.action)?;
            self.last_decision_statements = stmts;
            frontier = num;
            chain = next_c;
            let outcome = Tier3Outcome {
                number: num,
                accepted,
                reason: code,
                position: next_pos,
                chain: next_c,
            };
            verdicts.insert(num, outcome.clone());
            outcomes.push(outcome);
        }

        for u in &req.want_release {
            staging_progress.remove(u);
        }

        // 2. Directory deltas: check in-memory `account_dir_stamp` first! Zero SQL if unchanged!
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
        let mut changed_units = Vec::new();
        let release_set: BTreeSet<&UnitId> = req.want_release.iter().collect();
        let mut seen_units = BTreeSet::new();

        for unit in &req.attached_units {
            if release_set.contains(unit) || !seen_units.insert(unit) {
                continue;
            }
            if let Some(p) = unit.partition()
                && !self.can_read(account_id, p, now_ms)
            {
                detached_set.insert(p.clone());
                continue;
            }
            let stamp = self.unit_stamp.get(unit).copied().unwrap_or(0);
            if stamp > req.base {
                changed_units.push(unit.clone());
            }
        }
        changed_units.sort();
        let detached_partitions: Vec<PartitionId> = detached_set.into_iter().collect();

        // 4. Query SQLite ONLY for units whose in-memory stamp > req.base!
        let mut unit_deltas = Vec::new();
        for unit in changed_units {
            let rows = self.query_unit_delta_sql(&unit, req.base)?;
            if !rows.is_empty() {
                unit_deltas.push(UnitDelta {
                    unit,
                    cut: self.position,
                    rows,
                });
            }
        }

        // 5. Bounded staged pages for `want_attach` units (`P15`).
        let page_limit = req.page_rows_limit.max(1);
        let mut staged_pages = Vec::new();
        for unit in &req.want_attach {
            if let Some(p) = unit.partition()
                && !self.can_read(account_id, p, now_ms)
            {
                continue;
            }
            let all_rows = self.query_unit_all_rows_sql(unit)?;
            let total_pages = all_rows.len().div_ceil(page_limit).max(1) as u32;
            let (target_cut, page_idx) = match staging_progress.get(unit).copied() {
                Some((cut, idx)) if cut == self.position => (cut, idx),
                _ => (self.position, 0),
            };
            let start = (page_idx as usize) * page_limit;
            let end = (start + page_limit).min(all_rows.len());
            let page_rows = if start < all_rows.len() {
                all_rows[start..end].to_vec()
            } else {
                Vec::new()
            };
            let publish = page_idx + 1 >= total_pages;
            if publish {
                staging_progress.remove(unit);
            } else {
                staging_progress.insert(unit.clone(), (target_cut, page_idx + 1));
            }
            staged_pages.push(StagedPage {
                unit: unit.clone(),
                target_cut,
                page_index: page_idx,
                total_pages,
                rows: page_rows,
                publish,
            });
        }

        self.installations.insert(
            req.installation,
            CachedInstallation {
                account_id: account_id.to_owned(),
                frontier,
                chain,
                verdicts,
                staging_progress,
            },
        );

        Ok(Tier3SyncReply::Ok(Tier3SyncResponse {
            incarnation: self.incarnation,
            installation: req.installation,
            base: req.base,
            position: self.position,
            durable_position: self.durable_position,
            frontier,
            chain,
            outcomes,
            directory_deltas,
            detached_partitions,
            unit_deltas,
            staged_pages,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_one_sql(
        &mut self,
        actor: &str,
        ihex: &str,
        num: u64,
        next_c: Chain,
        next_pos: u64,
        now_ms: i64,
        action: &Tier3Action,
    ) -> Result<(bool, u8, usize), String> {
        // Precompute pure authorization & metadata checks from the in-memory mirror BEFORE
        // starting the SQLite IMMEDIATE transaction (minimizes lock hold time & avoids borrow split!).
        let precheck_can_read_parent = match action {
            Tier3Action::CreateRoot {
                parent_partition: Some(parent_p),
                ..
            } => self.can_read(actor, parent_p, now_ms),
            _ => false,
        };
        let precheck_part_exists = match action {
            Tier3Action::CreateRoot { group, root_id, .. } => {
                self.partitions.contains_key(&PartitionId::Root {
                    group: group.clone(),
                    root_id: root_id.clone(),
                })
            }
            _ => false,
        };
        let precheck_init_units = match action {
            Tier3Action::CreateRoot { group, root_id, .. } => {
                let part = PartitionId::Root {
                    group: group.clone(),
                    root_id: root_id.clone(),
                };
                self.initial_units_for_partition(&part)
            }
            Tier3Action::GrantMember { partition, .. } => self.initial_units_for_partition(partition),
            _ => Vec::new(),
        };
        let precheck_is_owner = match action {
            Tier3Action::GrantMember { partition, .. }
            | Tier3Action::RevokeMember { partition, .. }
            | Tier3Action::DeleteRoot { partition } => self.is_owner(actor, partition, now_ms),
            _ => false,
        };
        let precheck_owner_count = match action {
            Tier3Action::RevokeMember { partition, .. }
            | Tier3Action::LeavePartition { partition } => self.owner_count(partition, now_ms),
            _ => 0,
        };
        let precheck_can_read = match action {
            Tier3Action::RowWrite { partition, .. } => self.can_read(actor, partition, now_ms),
            _ => false,
        };
        let precheck_lazy = match action {
            Tier3Action::RowWrite {
                partition,
                collection,
                ..
            } => self.lazy_config(partition, collection),
            _ => None,
        };

        let mut stmts = 0usize;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        stmts += 1; // BEGIN IMMEDIATE

        // Apply action to SQLite and stage in-memory stamp updates to commit right after tx.commit()!
        let mut accepted = true;
        let mut code = 0u8;
        let mut touched_units: Vec<UnitId> = Vec::new();
        let mut dir_updates: Vec<(String, DirectoryDelta)> = Vec::new();
        let mut new_part: Option<(PartitionId, CachedPartitionMeta)> = None;
        let mut upsert_mem: Option<(PartitionId, String, CachedMembership)> = None;
        let mut del_mems: Vec<(PartitionId, String)> = Vec::new();
        let mut mark_part_deleted: Option<PartitionId> = None;
        let mut seg_update: Option<(PartitionId, String, u32, usize)> = None;

        match action {
            Tier3Action::CreateRoot {
                group,
                root_id,
                parent_partition,
                root_value,
            } => {
                let Some(gspec) = self.schema.groups.get(group).cloned() else {
                    accepted = false;
                    code = reason::MALFORMED;
                    let res = finish_verdict(
                        &tx, ihex, num, accepted, code, next_pos, next_c, self.sync_durable,
                    )?;
                    tx.commit().map_err(|e| e.to_string())?;
                    self.position = next_pos;
                    if self.sync_durable {
                        self.durable_position = next_pos;
                    }
                    return Ok((accepted, code, stmts + res + 1));
                };
                if !gspec.by_root {
                    accepted = false;
                    code = reason::MALFORMED;
                } else if let Some(ref want_parent) = gspec.through_parent {
                    match parent_partition {
                        Some(PartitionId::Root { group: pg, .. })
                            if pg == want_parent && precheck_can_read_parent => {}
                        Some(PartitionId::Root { .. }) => {
                            accepted = false;
                            code = reason::FORBIDDEN;
                        }
                        _ => {
                            accepted = false;
                            code = reason::MALFORMED;
                        }
                    }
                }
                let part = PartitionId::Root {
                    group: group.clone(),
                    root_id: root_id.clone(),
                };
                if accepted && precheck_part_exists {
                    accepted = false;
                    code = reason::EXISTS;
                }
                if accepted {
                    let pk = part.canonical_key();
                    let parent_key = parent_partition.as_ref().map(PartitionId::canonical_key);
                    tx.execute(
                        "INSERT INTO t3_partitions (partition_key, group_name, parent_key, deleted_at_pos)
                         VALUES (?1, ?2, ?3, NULL)",
                        params![pk, group, parent_key],
                    )
                    .map_err(|e| e.to_string())?;
                    stmts += 1;
                    tx.execute(
                        "INSERT INTO t3_memberships (partition_key, account_id, role, expires_at, granted_pos)
                         VALUES (?1, ?2, 1, NULL, ?3)",
                        params![pk, actor, next_pos as i64],
                    )
                    .map_err(|e| e.to_string())?;
                    stmts += 1;
                    tx.execute(
                        "INSERT INTO t3_rows (partition_key, collection, row_key, value, updated_pos, segment_index)
                         VALUES (?1, ?2, ?3, ?4, ?5, -1)",
                        params![pk, group, root_id, root_value, next_pos as i64],
                    )
                    .map_err(|e| e.to_string())?;
                    stmts += 1;
                    let delta = DirectoryDelta {
                        dir_pos: next_pos,
                        partition: part.clone(),
                        attached: true,
                        role: Some(Role::Owner),
                        expires_at: None,
                        initial_units: precheck_init_units,
                    };
                    let payload = serde_json::to_string(&delta).unwrap();
                    tx.execute(
                        "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                        params![next_pos as i64, actor, payload],
                    )
                    .map_err(|e| e.to_string())?;
                    stmts += 1;

                    new_part = Some((
                        part.clone(),
                        CachedPartitionMeta {
                            parent: parent_partition.clone(),
                            deleted_at_pos: None,
                        },
                    ));
                    upsert_mem = Some((
                        part.clone(),
                        actor.to_owned(),
                        CachedMembership {
                            role: Role::Owner,
                            expires_at: None,
                        },
                    ));
                    touched_units.push(UnitId::PartitionEager(part));
                    dir_updates.push((actor.to_owned(), delta));
                }
            }
            Tier3Action::GrantMember {
                partition,
                target_account,
                role,
                expires_at,
            } => {
                if !precheck_is_owner {
                    accepted = false;
                    code = reason::FORBIDDEN;
                } else {
                    let pk = partition.canonical_key();
                    let role_i = if *role == Role::Owner { 1i64 } else { 2i64 };
                    tx.execute(
                        "INSERT INTO t3_memberships (partition_key, account_id, role, expires_at, granted_pos)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(partition_key, account_id)
                         DO UPDATE SET role = excluded.role, expires_at = excluded.expires_at, granted_pos = excluded.granted_pos",
                        params![pk, target_account, role_i, expires_at, next_pos as i64],
                    )
                    .map_err(|e| e.to_string())?;
                    stmts += 1;
                    let delta = DirectoryDelta {
                        dir_pos: next_pos,
                        partition: partition.clone(),
                        attached: true,
                        role: Some(*role),
                        expires_at: *expires_at,
                        initial_units: precheck_init_units,
                    };
                    let payload = serde_json::to_string(&delta).unwrap();
                    tx.execute(
                        "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                        params![next_pos as i64, target_account, payload],
                    )
                    .map_err(|e| e.to_string())?;
                    stmts += 1;
                    upsert_mem = Some((
                        partition.clone(),
                        target_account.clone(),
                        CachedMembership {
                            role: *role,
                            expires_at: *expires_at,
                        },
                    ));
                    dir_updates.push((target_account.clone(), delta));
                }
            }
            Tier3Action::RevokeMember {
                partition,
                target_account,
            } => {
                if !precheck_is_owner {
                    accepted = false;
                    code = reason::FORBIDDEN;
                } else if let Some(existing) = self
                    .memberships_by_account
                    .get(target_account)
                    .and_then(|mm| mm.get(partition))
                {
                    if existing.role == Role::Owner && precheck_owner_count <= 1 {
                        accepted = false;
                        code = reason::FORBIDDEN;
                    } else {
                        let pk = partition.canonical_key();
                        tx.execute(
                            "DELETE FROM t3_memberships WHERE partition_key = ?1 AND account_id = ?2",
                            params![pk, target_account],
                        )
                        .map_err(|e| e.to_string())?;
                        stmts += 1;
                        let delta = DirectoryDelta {
                            dir_pos: next_pos,
                            partition: partition.clone(),
                            attached: false,
                            role: None,
                            expires_at: None,
                            initial_units: Vec::new(),
                        };
                        let payload = serde_json::to_string(&delta).unwrap();
                        tx.execute(
                            "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                            params![next_pos as i64, target_account, payload],
                        )
                        .map_err(|e| e.to_string())?;
                        stmts += 1;
                        del_mems.push((partition.clone(), target_account.clone()));
                        dir_updates.push((target_account.clone(), delta));
                    }
                } else {
                    accepted = false;
                    code = reason::MISSING;
                }
            }
            Tier3Action::LeavePartition { partition } => {
                if let Some(existing) = self
                    .memberships_by_account
                    .get(actor)
                    .and_then(|mm| mm.get(partition))
                {
                    if existing.role == Role::Owner && precheck_owner_count <= 1 {
                        accepted = false;
                        code = reason::FORBIDDEN;
                    } else {
                        let pk = partition.canonical_key();
                        tx.execute(
                            "DELETE FROM t3_memberships WHERE partition_key = ?1 AND account_id = ?2",
                            params![pk, actor],
                        )
                        .map_err(|e| e.to_string())?;
                        stmts += 1;
                        let delta = DirectoryDelta {
                            dir_pos: next_pos,
                            partition: partition.clone(),
                            attached: false,
                            role: None,
                            expires_at: None,
                            initial_units: Vec::new(),
                        };
                        let payload = serde_json::to_string(&delta).unwrap();
                        tx.execute(
                            "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                            params![next_pos as i64, actor, payload],
                        )
                        .map_err(|e| e.to_string())?;
                        stmts += 1;
                        del_mems.push((partition.clone(), actor.to_owned()));
                        dir_updates.push((actor.to_owned(), delta));
                    }
                } else {
                    accepted = false;
                    code = reason::MISSING;
                }
            }
            Tier3Action::DeleteRoot { partition } => {
                if !precheck_is_owner {
                    accepted = false;
                    code = reason::FORBIDDEN;
                } else {
                    let pk = partition.canonical_key();
                    tx.execute(
                        "UPDATE t3_partitions SET deleted_at_pos = ?1 WHERE partition_key = ?2",
                        params![next_pos as i64, pk],
                    )
                    .map_err(|e| e.to_string())?;
                    stmts += 1;
                    tx.execute("DELETE FROM t3_memberships WHERE partition_key = ?1", params![pk])
                        .map_err(|e| e.to_string())?;
                    stmts += 1;
                    let members: Vec<String> = self
                        .members_by_partition
                        .get(partition)
                        .map(|mm| mm.keys().cloned().collect())
                        .unwrap_or_default();
                    for acct in members {
                        let delta = DirectoryDelta {
                            dir_pos: next_pos,
                            partition: partition.clone(),
                            attached: false,
                            role: None,
                            expires_at: None,
                            initial_units: Vec::new(),
                        };
                        let payload = serde_json::to_string(&delta).unwrap();
                        tx.execute(
                            "INSERT INTO t3_dir_log (dir_pos, account_id, payload) VALUES (?1, ?2, ?3)",
                            params![next_pos as i64, acct, payload],
                        )
                        .map_err(|e| e.to_string())?;
                        stmts += 1;
                        del_mems.push((partition.clone(), acct.clone()));
                        dir_updates.push((acct, delta));
                    }
                    mark_part_deleted = Some(partition.clone());
                }
            }
            Tier3Action::RowWrite {
                partition,
                collection,
                key,
                value,
            } => {
                if !precheck_can_read {
                    accepted = false;
                    code = reason::FORBIDDEN;
                } else {
                    let pk = partition.canonical_key();
                    let seg_i: i64 = if let Some((_, cap)) = precheck_lazy {
                        let existing_seg: Option<i64> = tx
                            .query_row(
                                "SELECT segment_index FROM t3_rows
                                 WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                                params![pk, collection, key],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| e.to_string())?;
                        stmts += 1;
                        if let Some(s) = existing_seg {
                            s
                        } else {
                            let cur_seg = self
                                .active_segments
                                .get(&(partition.clone(), collection.clone()))
                                .copied()
                                .unwrap_or(0);
                            let cur_count = self
                                .segment_counts
                                .get(&(partition.clone(), collection.clone(), cur_seg))
                                .copied()
                                .unwrap_or(0);
                            let (chosen, next_cnt) = if cur_count >= cap {
                                (cur_seg + 1, 1)
                            } else {
                                (cur_seg, cur_count + 1)
                            };
                            seg_update = Some((partition.clone(), collection.clone(), chosen, next_cnt));
                            chosen as i64
                        }
                    } else {
                        -1
                    };

                    match value {
                        Some(bytes) => {
                            tx.execute(
                                "DELETE FROM t3_gone
                                 WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                                params![pk, collection, key],
                            )
                            .map_err(|e| e.to_string())?;
                            stmts += 1;
                            tx.execute(
                                "INSERT INTO t3_rows (partition_key, collection, row_key, value, updated_pos, segment_index)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                                 ON CONFLICT(partition_key, collection, row_key)
                                 DO UPDATE SET value = excluded.value, updated_pos = excluded.updated_pos, segment_index = excluded.segment_index",
                                params![pk, collection, key, bytes, next_pos as i64, seg_i],
                            )
                            .map_err(|e| e.to_string())?;
                            stmts += 1;
                        }
                        None => {
                            tx.execute(
                                "DELETE FROM t3_rows
                                 WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                                params![pk, collection, key],
                            )
                            .map_err(|e| e.to_string())?;
                            stmts += 1;
                            tx.execute(
                                "INSERT INTO t3_gone (partition_key, collection, row_key, gone_pos, segment_index)
                                 VALUES (?1, ?2, ?3, ?4, ?5)
                                 ON CONFLICT(partition_key, collection, row_key)
                                 DO UPDATE SET gone_pos = excluded.gone_pos, segment_index = excluded.segment_index",
                                params![pk, collection, key, next_pos as i64, seg_i],
                            )
                            .map_err(|e| e.to_string())?;
                            stmts += 1;
                        }
                    }
                    let unit = if seg_i < 0 {
                        UnitId::PartitionEager(partition.clone())
                    } else {
                        UnitId::Segment {
                            partition: partition.clone(),
                            collection: collection.clone(),
                            segment_index: seg_i as u32,
                        }
                    };
                    touched_units.push(unit);
                }
            }
        }

        stmts += finish_verdict(
            &tx,
            ihex,
            num,
            accepted,
            code,
            next_pos,
            next_c,
            self.sync_durable,
        )?;
        tx.commit().map_err(|e| e.to_string())?;
        stmts += 1; // COMMIT

        // Update in-memory stamps & mirrors strictly AFTER durable SQLite commit!
        self.position = next_pos;
        if self.sync_durable {
            self.durable_position = next_pos;
        }
        if let Some((p, meta)) = new_part {
            self.partitions.insert(p, meta);
        }
        if let Some(p) = mark_part_deleted {
            if let Some(m) = self.partitions.get_mut(&p) {
                m.deleted_at_pos = Some(next_pos);
            }
            self.partition_auth_stamp.insert(p, next_pos);
        }
        if let Some((p, acct, m)) = upsert_mem {
            self.partition_auth_stamp.insert(p.clone(), next_pos);
            self.memberships_by_account
                .entry(acct.clone())
                .or_default()
                .insert(p.clone(), m.clone());
            self.members_by_partition
                .entry(p)
                .or_default()
                .insert(acct, m);
        }
        for (p, acct) in del_mems {
            self.partition_auth_stamp.insert(p.clone(), next_pos);
            if let Some(mm) = self.memberships_by_account.get_mut(&acct) {
                mm.remove(&p);
            }
            if let Some(pm) = self.members_by_partition.get_mut(&p) {
                pm.remove(&acct);
            }
        }
        if let Some((p, coll, seg, cnt)) = seg_update {
            self.active_segments.insert((p.clone(), coll.clone()), seg);
            self.segment_counts.insert((p, coll, seg), cnt);
        }
        for u in touched_units {
            self.unit_stamp.insert(u, next_pos);
        }
        for (acct, _) in dir_updates {
            self.account_dir_stamp.insert(acct, next_pos);
        }

        Ok((accepted, code, stmts))
    }

    fn query_unit_delta_sql(&mut self, unit: &UnitId, base: u64) -> Result<Vec<RowDelta>, String> {
        let mut out = Vec::new();
        match unit {
            UnitId::AccountRoots => {}
            UnitId::PartitionEager(p) => {
                let pk = p.canonical_key();
                self.last_reply_sql_queries += 1;
                let mut stmt = self
                    .conn
                    .prepare_cached(
                        "SELECT collection, row_key, value FROM t3_rows
                         WHERE partition_key = ?1 AND segment_index = -1 AND updated_pos > ?2
                         ORDER BY collection, row_key",
                    )
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map(params![pk, base as i64], |r| {
                        Ok(RowDelta {
                            collection: r.get(0)?,
                            key: r.get(1)?,
                            value: Some(r.get(2)?),
                        })
                    })
                    .map_err(|e| e.to_string())?;
                for r in rows {
                    out.push(r.map_err(|e| e.to_string())?);
                }
                if base > 0 {
                    self.last_reply_sql_queries += 1;
                    let mut gstmt = self
                        .conn
                        .prepare_cached(
                            "SELECT collection, row_key FROM t3_gone
                             WHERE partition_key = ?1 AND segment_index = -1 AND gone_pos > ?2
                             ORDER BY collection, row_key",
                        )
                        .map_err(|e| e.to_string())?;
                    let grows = gstmt
                        .query_map(params![pk, base as i64], |r| {
                            Ok(RowDelta {
                                collection: r.get(0)?,
                                key: r.get(1)?,
                                value: None,
                            })
                        })
                        .map_err(|e| e.to_string())?;
                    for r in grows {
                        out.push(r.map_err(|e| e.to_string())?);
                    }
                }
            }
            UnitId::Segment {
                partition,
                collection,
                segment_index,
            } => {
                let pk = partition.canonical_key();
                self.last_reply_sql_queries += 1;
                let mut stmt = self
                    .conn
                    .prepare_cached(
                        "SELECT collection, row_key, value FROM t3_rows
                         WHERE partition_key = ?1 AND collection = ?2 AND segment_index = ?3 AND updated_pos > ?4
                         ORDER BY row_key",
                    )
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map(params![pk, collection, *segment_index as i64, base as i64], |r| {
                        Ok(RowDelta {
                            collection: r.get(0)?,
                            key: r.get(1)?,
                            value: Some(r.get(2)?),
                        })
                    })
                    .map_err(|e| e.to_string())?;
                for r in rows {
                    out.push(r.map_err(|e| e.to_string())?);
                }
                if base > 0 {
                    self.last_reply_sql_queries += 1;
                    let mut gstmt = self
                        .conn
                        .prepare_cached(
                            "SELECT collection, row_key FROM t3_gone
                             WHERE partition_key = ?1 AND collection = ?2 AND segment_index = ?3 AND gone_pos > ?4
                             ORDER BY row_key",
                        )
                        .map_err(|e| e.to_string())?;
                    let grows = gstmt
                        .query_map(params![pk, collection, *segment_index as i64, base as i64], |r| {
                            Ok(RowDelta {
                                collection: r.get(0)?,
                                key: r.get(1)?,
                                value: None,
                            })
                        })
                        .map_err(|e| e.to_string())?;
                    for r in grows {
                        out.push(r.map_err(|e| e.to_string())?);
                    }
                }
            }
        }
        Ok(out)
    }

    fn query_unit_all_rows_sql(&mut self, unit: &UnitId) -> Result<Vec<(String, String, Vec<u8>)>, String> {
        let mut out = Vec::new();
        match unit {
            UnitId::AccountRoots => {}
            UnitId::PartitionEager(p) => {
                let pk = p.canonical_key();
                self.last_reply_sql_queries += 1;
                let mut stmt = self
                    .conn
                    .prepare_cached(
                        "SELECT collection, row_key, value FROM t3_rows
                         WHERE partition_key = ?1 AND segment_index = -1
                         ORDER BY collection, row_key",
                    )
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map(params![pk], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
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
                self.last_reply_sql_queries += 1;
                let mut stmt = self
                    .conn
                    .prepare_cached(
                        "SELECT collection, row_key, value FROM t3_rows
                         WHERE partition_key = ?1 AND collection = ?2 AND segment_index = ?3
                         ORDER BY row_key",
                    )
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map(params![pk, collection, *segment_index as i64], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .map_err(|e| e.to_string())?;
                for r in rows {
                    out.push(r.map_err(|e| e.to_string())?);
                }
            }
        }
        Ok(out)
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_verdict(
    tx: &rusqlite::Transaction<'_>,
    ihex: &str,
    num: u64,
    accepted: bool,
    code: u8,
    next_pos: u64,
    next_c: Chain,
    sync_durable: bool,
) -> Result<usize, String> {
    tx.execute(
        "INSERT INTO t3_verdicts (installation_hex, action_number, accepted, reason, position, chain)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            ihex,
            num as i64,
            if accepted { 1i64 } else { 0i64 },
            code as i64,
            next_pos as i64,
            next_c.as_slice()
        ],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "UPDATE t3_installations SET frontier = ?1, chain = ?2 WHERE installation_hex = ?3",
        params![num as i64, next_c.as_slice(), ihex],
    )
    .map_err(|e| e.to_string())?;
    if sync_durable {
        tx.execute(
            "UPDATE t3_meta SET position = ?1, durable_position = ?1 WHERE id = 1",
            params![next_pos as i64],
        )
        .map_err(|e| e.to_string())?;
    } else {
        tx.execute(
            "UPDATE t3_meta SET position = ?1 WHERE id = 1",
            params![next_pos as i64],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(3)
}
