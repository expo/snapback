//! Pure-Rust deterministic Tier-3 reference server (`LLP 5000` §8.2, `LLP 5000.006`,
//! `LLP 5000.007 D1–D2`).
//!
//! Zero SQL, zero system clock, zero randomness: every reply is a pure function of
//! the sequence of `(account_id, now_ms, request)` calls and explicit restores.
//! `Tier3SqlServer` is held to this reference byte-for-byte over canonical binary wire
//! encoding (`snapback6_wire::tier3_wire::encode_tier3_reply`)!
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000#82-the-wire-is-a-function-and-the-server-equals-a-reference — pure-Rust reference server with zero SQL/clock/randomness
// @ref LLP 5000.006#22-finite-stateless-keyset-transfers--append-only-sealed-segments — stateless (collection, row_key) keyset cursor with frozen finite catchup_end_pos
// @ref LLP 5000.007#d1-unified-reference-first-tier-3-engine--canonical-binary-wire — unified Tier-3 reference with AccountRoots, maintained fields, RowOp, ConditionalBackfill, and attached_version
use std::collections::{BTreeMap, BTreeSet};

use snapback6_schema::releases::{enforce_declared_bounds, enforce_declared_bounds_on_row};
use snapback6_wire::row::{FieldValue, Operation, Row};
use snapback6_wire::rules::{
    CallerPolicy, OpEvalContext, OpEvalOutcome, OpRole, OpSlotLookup, OpSnapshot, eval_closed_form,
};
use snapback6_wire::tier3_wire::ResolvedRowWrite;
use snapback6_wire::{Chain, Installation, genesis_chain, next_chain, reason};

use crate::types::{
    DirectoryDelta, DurabilityModeFlag, PartitionId, Role, RowDelta, SeededFault, StagedPage,
    Tier3Action, Tier3Outcome, Tier3Refusal, Tier3Schema, Tier3SyncReply, Tier3SyncRequest,
    Tier3SyncResponse, TransferCursor, TransferPhase, UnitDelta, UnitId, attached_units_digest,
};

#[derive(Clone, Debug)]
struct PartitionMeta {
    parent: Option<PartitionId>,
    deleted_at_pos: Option<u64>,
    order_key: i64,
}

#[derive(Clone, Debug)]
struct MembershipState {
    role: Role,
    expires_at: Option<i64>,
    #[allow(dead_code)]
    granted_pos: u64,
}

#[derive(Clone, Debug)]
struct RowEntry {
    value: Vec<u8>,
    updated_pos: u64,
    /// `None` = eager child row, `Some(seg)` = lazy segment row; `is_root = true` = `AccountRoots` row.
    segment_index: Option<u32>,
    is_root: bool,
}

#[derive(Clone, Debug)]
struct GoneEntry {
    gone_pos: u64,
    segment_index: Option<u32>,
    is_root: bool,
}

#[derive(Clone, Debug)]
struct InstallationState {
    account_id: String,
    frontier: u64,
    chain: Chain,
    verdicts: BTreeMap<u64, Tier3Outcome>,
    attached_version: u64,
    attached_set: BTreeSet<UnitId>,
    prev_attached_version: Option<u64>,
    prev_attached_set: BTreeSet<UnitId>,
}

struct RefDecision {
    accepted: bool,
    reason: u8,
    app_reason: u16,
    written_units: Vec<UnitId>,
    server_stamps: Vec<(u32, i64)>,
    resolved_writes: Vec<ResolvedRowWrite>,
}

impl RefDecision {
    fn refused(reason: u8, app_reason: u16) -> Self {
        Self {
            accepted: false,
            reason,
            app_reason,
            written_units: Vec::new(),
            server_stamps: Vec::new(),
            resolved_writes: Vec::new(),
        }
    }

    fn accepted(
        written_units: Vec<UnitId>,
        server_stamps: Vec<(u32, i64)>,
        resolved_writes: Vec<ResolvedRowWrite>,
    ) -> Self {
        Self {
            accepted: true,
            reason: 0,
            app_reason: 0,
            written_units,
            server_stamps,
            resolved_writes,
        }
    }
}

struct RefOpSnapshot<'a> {
    srv: &'a ReferenceTier3Server,
    actor: &'a str,
    now_ms: i64,
    partitions: &'a [PartitionId],
}

impl OpSnapshot for RefOpSnapshot<'_> {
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
        let row = self
            .srv
            .rows
            .get(&(p.clone(), collection.to_owned(), key.to_owned()))
            .and_then(|e| Row::decode(&e.value).ok());
        OpSlotLookup::Held(row)
    }

    fn read_root(&self, partition_idx: u8) -> Option<(String, String, OpSlotLookup)> {
        let PartitionId::Root { group, root_id } = self.partitions.get(partition_idx as usize)? else {
            return None;
        };
        let p = PartitionId::Root {
            group: group.clone(),
            root_id: root_id.clone(),
        };
        let row = self
            .srv
            .rows
            .get(&(p, group.clone(), root_id.clone()))
            .and_then(|e| Row::decode(&e.value).ok());
        Some((group.clone(), root_id.clone(), OpSlotLookup::Held(row)))
    }

    fn read_parent_root(&self, partition_idx: u8) -> OpSlotLookup {
        let Some(p) = self.partitions.get(partition_idx as usize) else {
            return OpSlotLookup::Held(None);
        };
        let Some(parent) = self.srv.partitions.get(p).and_then(|m| m.parent.as_ref()) else {
            return OpSlotLookup::Held(None);
        };
        // Strict `LLP 5000 §8.4` disclosure gate: direct child guests who cannot read the
        // parent partition NEVER observe parent root fields!
        if self.actor != "__snapback_service__" && !self.srv.can_read(self.actor, parent, self.now_ms)
        {
            return OpSlotLookup::Held(None);
        }
        let PartitionId::Root { group, root_id } = parent else {
            return OpSlotLookup::Held(None);
        };
        let row = self
            .srv
            .rows
            .get(&(parent.clone(), group.clone(), root_id.clone()))
            .and_then(|e| Row::decode(&e.value).ok());
        OpSlotLookup::Held(row)
    }
}

#[derive(Clone, Debug)]
struct SnapshotPoint {
    position: u64,
    monotonic_clock_ms: i64,
    partitions: BTreeMap<PartitionId, PartitionMeta>,
    memberships: BTreeMap<(PartitionId, String), MembershipState>,
    dir_log: Vec<(u64, String, DirectoryDelta)>,
    rows: BTreeMap<(PartitionId, String, String), RowEntry>,
    gone: BTreeMap<(PartitionId, String, String), GoneEntry>,
    active_segments: BTreeMap<(PartitionId, String), u32>,
    segment_stats: BTreeMap<(PartitionId, String, u32), (usize, usize)>,
    installations: BTreeMap<Installation, InstallationState>,
}

#[derive(Clone, Debug)]
pub struct ReferenceTier3Server {
    schema: Tier3Schema,
    incarnation: u64,
    position: u64,
    durable_position: u64,
    monotonic_clock_ms: i64,
    durability_mode: DurabilityModeFlag,
    partitions: BTreeMap<PartitionId, PartitionMeta>,
    memberships: BTreeMap<(PartitionId, String), MembershipState>,
    dir_log: Vec<(u64, String, DirectoryDelta)>,
    rows: BTreeMap<(PartitionId, String, String), RowEntry>,
    gone: BTreeMap<(PartitionId, String, String), GoneEntry>,
    /// `(partition, lazy_collection) -> current active tail segment index`.
    active_segments: BTreeMap<(PartitionId, String), u32>,
    /// `(partition, lazy_collection, seg_idx) -> (row_count, total_bytes)`.
    segment_stats: BTreeMap<(PartitionId, String, u32), (usize, usize)>,
    installations: BTreeMap<Installation, InstallationState>,
    history: BTreeMap<u64, SnapshotPoint>,
    pub seeded_fault: SeededFault,
}

impl ReferenceTier3Server {
    pub fn new(schema: Tier3Schema, incarnation: u64, sync_durable: bool) -> Self {
        let mode = if sync_durable {
            DurabilityModeFlag::SyncArchive
        } else {
            DurabilityModeFlag::AsyncArchive
        };
        Self::with_durability_mode(schema, incarnation, mode)
    }

    pub fn with_durability_mode(
        schema: Tier3Schema,
        incarnation: u64,
        durability_mode: DurabilityModeFlag,
    ) -> Self {
        let mut s = Self {
            schema,
            incarnation,
            position: 0,
            durable_position: 0,
            monotonic_clock_ms: 0,
            durability_mode,
            partitions: BTreeMap::new(),
            memberships: BTreeMap::new(),
            dir_log: Vec::new(),
            rows: BTreeMap::new(),
            gone: BTreeMap::new(),
            active_segments: BTreeMap::new(),
            segment_stats: BTreeMap::new(),
            installations: BTreeMap::new(),
            history: BTreeMap::new(),
            seeded_fault: SeededFault::None,
        };
        s.partitions.insert(
            PartitionId::Everyone,
            PartitionMeta {
                parent: None,
                deleted_at_pos: None,
                order_key: 0,
            },
        );
        s.record_history();
        s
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

    /// Server-side durability gate (`LLP 5000.007 D2.3`): `C` in `Ephemeral`, `D` in archive modes.
    pub fn effective_gate_pos(&self) -> u64 {
        match self.durability_mode {
            DurabilityModeFlag::Ephemeral => self.position,
            DurabilityModeFlag::AsyncArchive | DurabilityModeFlag::SyncArchive => {
                self.durable_position
            }
        }
    }

    pub fn advance_durable(&mut self, pos: u64) {
        if self.durability_mode != DurabilityModeFlag::Ephemeral {
            self.durable_position = self.durable_position.max(pos.min(self.position));
        }
    }

    pub fn set_schema_release(&mut self, manifest: snapback6_schema::releases::ReleaseManifest) {
        self.schema.release = Some(manifest);
    }

    pub fn register_installation(&mut self, account_id: &str, installation: Installation) {
        self.installations
            .entry(installation)
            .or_insert_with(|| InstallationState {
                account_id: account_id.to_owned(),
                frontier: 0,
                chain: genesis_chain(&installation, self.incarnation),
                verdicts: BTreeMap::new(),
                attached_version: 0,
                attached_set: BTreeSet::new(),
                prev_attached_version: None,
                prev_attached_set: BTreeSet::new(),
            });
        self.record_history();
    }

    fn record_history(&mut self) {
        self.history.insert(
            self.position,
            SnapshotPoint {
                position: self.position,
                monotonic_clock_ms: self.monotonic_clock_ms,
                partitions: self.partitions.clone(),
                memberships: self.memberships.clone(),
                dir_log: self.dir_log.clone(),
                rows: self.rows.clone(),
                gone: self.gone.clone(),
                active_segments: self.active_segments.clone(),
                segment_stats: self.segment_stats.clone(),
                installations: self.installations.clone(),
            },
        );
    }

    /// Restores the server to historical `target_pos` (`LLP 5000.006 §5.5`, `LLP 5000.007 D2.4`):
    /// allocates a new `incarnation` while **preserving recoverable installation frontiers,
    /// chains, and verdicts strictly through `target_pos`** for chain-equality reconciliation!
    pub fn restore_to_position(&mut self, target_pos: u64, new_incarnation: u64) -> Result<(), String> {
        let snap = self
            .history
            .get(&target_pos)
            .cloned()
            .ok_or_else(|| format!("no snapshot recorded at position {target_pos}"))?;
        let next_inc = if self.seeded_fault == SeededFault::P13ReuseIncarnation {
            self.incarnation
        } else {
            new_incarnation
        };
        self.incarnation = next_inc;
        self.position = snap.position;
        self.monotonic_clock_ms = snap.monotonic_clock_ms;
        self.durable_position = if self.durability_mode == DurabilityModeFlag::Ephemeral {
            0
        } else {
            snap.position
        };
        self.partitions = snap.partitions;
        self.memberships = snap.memberships;
        self.dir_log = snap.dir_log;
        self.rows = snap.rows;
        self.gone = snap.gone;
        self.active_segments = snap.active_segments;
        self.segment_stats = snap.segment_stats;
        // Preserve recoverable decision identities (frontiers, chains, verdicts) up to target_pos;
        // normalize fresh-incarnation genesis chain only for frontier-0 installations!
        self.installations = snap.installations;
        for (inst_id, st) in &mut self.installations {
            if st.frontier == 0 {
                st.chain = genesis_chain(inst_id, next_inc);
            }
            st.attached_version = 0;
            st.attached_set.clear();
            st.prev_attached_version = None;
            st.prev_attached_set.clear();
        }
        self.history.retain(|&p, _| p <= target_pos);
        Ok(())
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
                    if let Some(m) = self.memberships.get(&(p.clone(), account_id.to_owned()))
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

    pub fn is_owner(&self, account_id: &str, partition: &PartitionId, now_ms: i64) -> bool {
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
                    .memberships
                    .get(&(partition.clone(), account_id.to_owned()))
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

    /// Snapshot all currently readable rows of one unit whose `updated_pos <= max_pos`
    /// (sorted by `(collection, key)`). Used by `TransferPhase::Scan` so scans are strictly
    /// finite under continuous writes (`LLP 5000.006 §2.2`).
    pub fn snapshot_unit_rows_up_to(
        &self,
        account_id: &str,
        unit: &UnitId,
        max_pos: u64,
        now_ms: i64,
    ) -> BTreeMap<(String, String), Vec<u8>> {
        let mut out = BTreeMap::new();
        match unit {
            UnitId::AccountRoots => {
                for ((p, c, k), entry) in &self.rows {
                    if entry.is_root
                        && entry.updated_pos <= max_pos
                        && self.can_read(account_id, p, now_ms)
                    {
                        out.insert((c.clone(), k.clone()), entry.value.clone());
                    }
                }
            }
            UnitId::PartitionEager(p) => {
                for ((rp, c, k), entry) in &self.rows {
                    if rp == p
                        && !entry.is_root
                        && entry.segment_index.is_none()
                        && entry.updated_pos <= max_pos
                    {
                        out.insert((c.clone(), k.clone()), entry.value.clone());
                    }
                }
            }
            UnitId::Segment {
                partition,
                collection,
                segment_index,
            } => {
                for ((rp, c, k), entry) in &self.rows {
                    if rp == partition
                        && c == collection
                        && !entry.is_root
                        && entry.segment_index == Some(*segment_index)
                        && entry.updated_pos <= max_pos
                    {
                        out.insert((c.clone(), k.clone()), entry.value.clone());
                    }
                }
            }
        }
        out
    }

    pub fn snapshot_unit_rows_for(
        &self,
        account_id: &str,
        unit: &UnitId,
        now_ms: i64,
    ) -> BTreeMap<(String, String), Vec<u8>> {
        self.snapshot_unit_rows_up_to(account_id, unit, u64::MAX, now_ms)
    }

    fn expand_through_descendants(&self, root: &PartitionId) -> Vec<PartitionId> {
        let mut out = vec![root.clone()];
        let mut idx = 0;
        while idx < out.len() {
            let cur = out[idx].clone();
            for (p, meta) in &self.partitions {
                if meta.parent.as_ref() == Some(&cur) && !out.contains(p) {
                    out.push(p.clone());
                }
            }
            idx += 1;
        }
        out
    }

    /// Back-compat snapshot helper for non-`AccountRoots` units.
    pub fn snapshot_unit_rows(&self, unit: &UnitId) -> BTreeMap<(String, String), Vec<u8>> {
        self.snapshot_unit_rows_for("", unit, 0)
    }

    /// Handle one Tier-3 sync request as a pure function of `(account_id, now_ms, req)`.
    pub fn handle_sync(
        &mut self,
        account_id: &str,
        now_ms: i64,
        req: &Tier3SyncRequest,
    ) -> Tier3SyncReply {
        // 1. Check incarnation — carry preserved verdicts/frontier/chain for chain-equality restore!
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
            return Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
                server_incarnation: self.incarnation,
                restored_frontier,
                restored_chain,
                preserved_verdicts,
            });
        }
        if req.base > self.position {
            return Tier3SyncReply::Refused(Tier3Refusal::WrongBase);
        }

        // Check schema family if a release manifest is attached (`LLP 5000.007 D4` Tier 4).
        if let Some(rel) = &self.schema.release
            && req.schema_family != 0
            && req.schema_family < rel.schema.family
        {
            return Tier3SyncReply::Refused(Tier3Refusal::FamilyRetired {
                min_schema_family: rel.schema.family,
            });
        }

        // 2. Load or initialize installation state & verify account binding.
        let inst_entry = self.installations.get(&req.installation).cloned();
        let (
            mut frontier,
            mut chain,
            mut verdicts,
            mut attached_version,
            mut attached_set,
            mut prev_attached_version,
            mut prev_attached_set,
        ) = match inst_entry {
            Some(st) => {
                if st.account_id != account_id {
                    return Tier3SyncReply::Refused(Tier3Refusal::Unauthorized);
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

        // 3. Chain & copied-store check (`LLP 5000.000` P14).
        let expected_chain_before = if req.first_number == 1 {
            genesis_chain(&req.installation, self.incarnation)
        } else if let Some(prev) = verdicts.get(&(req.first_number - 1)) {
            prev.chain
        } else {
            return Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                server_frontier: frontier,
                server_chain: chain,
                matched_verdicts: Vec::new(),
            });
        };

        if req.chain != expected_chain_before {
            return Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                server_frontier: frontier,
                server_chain: chain,
                matched_verdicts: Vec::new(),
            });
        }

        // Check if submitted actions overlap already-decided numbers with divergent chains (P14).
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
                        return Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                            server_frontier: frontier,
                            server_chain: chain,
                            matched_verdicts,
                        });
                    }
                }
            }
        }

        // 4. Reconcile idempotent server-stored attached set (`LLP 5000.007 D1.2`).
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
                // Exact match: reuse server's stored attached set (zero poll bloat!).
            } else if prev_attached_version == Some(req.attached_version) {
                let prev_vec: Vec<UnitId> = prev_attached_set.iter().cloned().collect();
                if req.attached_digest == attached_units_digest(&prev_vec) {
                    // Lost-reply idempotent retry: roll back to prev_attached_set and replay!
                    attached_set = prev_attached_set.clone();
                    attached_version = req.attached_version;
                } else {
                    return Tier3SyncReply::Refused(Tier3Refusal::AttachedResyncRequired {
                        server_attached_version: attached_version,
                    });
                }
            } else {
                return Tier3SyncReply::Refused(Tier3Refusal::AttachedResyncRequired {
                    server_attached_version: attached_version,
                });
            }
        }

        // 5. Decide submitted actions (prefix fitting `max_reply_bytes` per LLP 5000.006 §2.1!).
        let budget = if req.max_reply_bytes == 0 {
            usize::MAX
        } else {
            req.max_reply_bytes as usize
        };
        let mut used_bytes = 128usize; // response header reserve
        let mut outcomes = Vec::new();
        for (idx, sub) in req.actions.iter().enumerate() {
            let num = req.first_number + idx as u64;
            let op_bytes = sub.action.encode_binary();
            if num <= frontier {
                if let Some(existing) = verdicts.get(&num) {
                    outcomes.push(existing.clone());
                    used_bytes += 96;
                }
                continue;
            }
            if !outcomes.is_empty() && used_bytes + 128 > budget {
                break;
            }
            let next_c = next_chain(&chain, &sub.salt, &op_bytes);
            let dec = self.decide_one(account_id, now_ms, &sub.action);
            frontier = num;
            chain = next_c;
            let outcome = Tier3Outcome {
                number: num,
                accepted: dec.accepted,
                reason: dec.reason,
                app_reason: dec.app_reason,
                position: self.position,
                chain: next_c,
                written_units: dec.written_units,
                server_stamps: dec.server_stamps,
                resolved_writes: dec.resolved_writes,
            };
            verdicts.insert(num, outcome.clone());
            outcomes.push(outcome);
            used_bytes += 96;
        }

        // 6. Collect directory deltas strictly after `req.base` for `account_id`.
        let mut directory_deltas: Vec<DirectoryDelta> = self
            .dir_log
            .iter()
            .filter(|(pos, acct, _)| *pos > req.base && acct == account_id)
            .map(|(_, _, d)| d.clone())
            .collect();
        if self.seeded_fault == SeededFault::P12DelayDetach {
            directory_deltas.retain(|d| d.attached);
        }

        // 7. Compute detached partitions (including O(1) deleted roots & `through` revocations!).
        let mut detached_set = BTreeSet::new();
        for unit in &attached_set {
            if let Some(p) = unit.partition()
                && !self.can_read(account_id, p, now_ms)
            {
                detached_set.insert(p.clone());
            }
        }
        // Also detect newly deleted/revoked/expired partitions visible in AccountRoots when attached.
        if attached_set.contains(&UnitId::AccountRoots) {
            for (p, meta) in &self.partitions {
                if let PartitionId::Root { .. } = p
                    && let Some(mem) = self
                        .memberships
                        .get(&(p.clone(), account_id.to_owned()))
                    && (meta.deleted_at_pos.is_some_and(|dp| dp > req.base)
                        || mem.expires_at.is_some_and(|exp| now_ms >= exp))
                {
                    detached_set.insert(p.clone());
                }
            }
        }
        if self.seeded_fault == SeededFault::P12DelayDetach {
            detached_set.clear();
        }
        let detached_partitions: Vec<PartitionId> = detached_set.iter().cloned().collect();

        // Update attached set for explicit releases & detaches cleanly.
        let mut next_attached = attached_set.clone();
        for rel in &req.want_release {
            next_attached.remove(rel);
        }
        next_attached.retain(|u| u.partition().is_none_or(|p| !detached_set.contains(p)));

        // Build per-unit behind cut map (`LLP 5000.006 §2.1`).
        let behind_map: BTreeMap<&UnitId, u64> =
            req.behind_units.iter().map(|(u, c)| (u, *c)).collect();

        // 8. Collect unit deltas (respecting `max_reply_bytes` & listing `deferred_units`!).
        let mut unit_deltas = Vec::new();
        let mut deferred_units = Vec::new();
        let mut admitted_any_unit = false;

        for unit in &next_attached {
            if let Some(p) = unit.partition()
                && (detached_set.contains(p) || !self.can_read(account_id, p, now_ms))
            {
                continue;
            }
            let unit_base = behind_map.get(unit).copied().unwrap_or(req.base);
            let rows = self.collect_unit_delta(
                account_id,
                unit,
                unit_base,
                now_ms,
                &directory_deltas,
                &detached_set,
            );
            if !rows.is_empty() {
                let delta_bytes: usize = rows
                    .iter()
                    .map(|r| 32 + r.collection.len() + r.key.len() + r.value.as_ref().map_or(0, Vec::len))
                    .sum();
                if admitted_any_unit && used_bytes + delta_bytes > budget {
                    deferred_units.push(unit.clone());
                    continue;
                }
                used_bytes += delta_bytes;
                admitted_any_unit = true;
                let reported_cut = if self.seeded_fault == SeededFault::P7TwoCutsTear {
                    self.position.saturating_sub(1)
                } else {
                    self.position
                };
                unit_deltas.push(UnitDelta {
                    unit: unit.clone(),
                    cut: reported_cut,
                    rows,
                });
            }
        }

        // 9. Stateless client-owned `(collection, row_key)` keyset transfers with finite `catchup_end_pos`!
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
            let page = self.serve_keyset_transfer_step(account_id, &cursor, page_limit, now_ms);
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

        self.installations.insert(
            req.installation,
            InstallationState {
                account_id: account_id.to_owned(),
                frontier,
                chain,
                verdicts,
                attached_version,
                attached_set,
                prev_attached_version,
                prev_attached_set,
            },
        );
        self.record_history();

        Tier3SyncReply::Ok(Tier3SyncResponse {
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
        })
    }

    fn serve_keyset_transfer_step(
        &self,
        account_id: &str,
        cursor: &TransferCursor,
        page_limit: usize,
        now_ms: i64,
    ) -> StagedPage {
        match cursor.phase {
            TransferPhase::Scan => {
                let all_rows = self.snapshot_unit_rows_up_to(
                    account_id,
                    &cursor.unit,
                    cursor.start_pos,
                    now_ms,
                );
                let total_pages = all_rows.len().div_ceil(page_limit).max(1) as u32;
                let remaining: Vec<(String, String, Vec<u8>)> = all_rows
                    .into_iter()
                    .filter(|((c, k), _)| match (&cursor.last_collection, &cursor.last_key) {
                        (Some(lc), Some(lk)) => (c.as_str(), k.as_str()) > (lc.as_str(), lk.as_str()),
                        _ => true,
                    })
                    .map(|((c, k), v)| (c, k, v))
                    .collect();

                // Fast path: whole unit fits in a single fresh scan page!
                if cursor.last_key.is_none() && remaining.len() <= page_limit {
                    return StagedPage {
                        unit: cursor.unit.clone(),
                        target_cut: self.position,
                        page_index: 0,
                        total_pages: 1,
                        rows: remaining,
                        tombstones: Vec::new(),
                        next_cursor: None,
                        restart_required: false,
                        publish: true,
                    };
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
                    StagedPage {
                        unit: cursor.unit.clone(),
                        target_cut: cursor.start_pos,
                        page_index: 0,
                        total_pages,
                        rows: page_rows,
                        tombstones: Vec::new(),
                        next_cursor: Some(next_cursor),
                        restart_required: false,
                        publish: false,
                    }
                } else if self.position == cursor.start_pos {
                    // Zero commits occurred during scan -> publish immediately at start_pos!
                    StagedPage {
                        unit: cursor.unit.clone(),
                        target_cut: cursor.start_pos,
                        page_index: total_pages.saturating_sub(1),
                        total_pages,
                        rows: page_rows,
                        tombstones: Vec::new(),
                        next_cursor: None,
                        restart_required: false,
                        publish: true,
                    }
                } else {
                    // Freeze finite `catchup_end_pos = self.position` so Catchup ALWAYS terminates!
                    let next_cursor = TransferCursor {
                        unit: cursor.unit.clone(),
                        start_pos: cursor.start_pos,
                        catchup_end_pos: Some(self.position),
                        last_collection: None,
                        last_key: None,
                        last_catchup_pos: cursor.start_pos,
                        phase: TransferPhase::Catchup,
                    };
                    StagedPage {
                        unit: cursor.unit.clone(),
                        target_cut: self.position,
                        page_index: total_pages.saturating_sub(1),
                        total_pages: total_pages + 1,
                        rows: page_rows,
                        tombstones: Vec::new(),
                        next_cursor: Some(next_cursor),
                        restart_required: false,
                        publish: false,
                    }
                }
            }
            TransferPhase::Catchup => {
                let end_pos = cursor.catchup_end_pos.unwrap_or(self.position);
                // Reconstruct finite delta set strictly within `(start_pos, end_pos]` using
                // the historical snapshot at `end_pos` (or current state if `end_pos == self.position`).
                let snap = self.history.get(&end_pos);
                let (rows_map, gone_map) = match snap {
                    Some(s) => (&s.rows, &s.gone),
                    None => (&self.rows, &self.gone),
                };

                let mut changes: Vec<(u64, String, String, Option<Vec<u8>>)> = Vec::new();
                for ((p, c, k), entry) in rows_map {
                    if entry.updated_pos > cursor.start_pos
                        && entry.updated_pos <= end_pos
                        && unit_owns_entry(&cursor.unit, p, c, entry.segment_index, entry.is_root)
                        && (cursor.unit != UnitId::AccountRoots || self.can_read(account_id, p, now_ms))
                    {
                        changes.push((entry.updated_pos, c.clone(), k.clone(), Some(entry.value.clone())));
                    }
                }
                for ((p, c, k), entry) in gone_map {
                    if entry.gone_pos > cursor.start_pos
                        && entry.gone_pos <= end_pos
                        && unit_owns_entry(&cursor.unit, p, c, entry.segment_index, entry.is_root)
                    {
                        changes.push((entry.gone_pos, c.clone(), k.clone(), None));
                    }
                }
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
                StagedPage {
                    unit: cursor.unit.clone(),
                    target_cut: end_pos,
                    page_index: 0,
                    total_pages: 1,
                    rows: page_rows,
                    tombstones,
                    next_cursor,
                    restart_required: false,
                    publish: !has_more,
                }
            }
        }
    }

    fn collect_unit_delta(
        &self,
        account_id: &str,
        unit: &UnitId,
        base: u64,
        now_ms: i64,
        directory_deltas: &[DirectoryDelta],
        detached_set: &BTreeSet<PartitionId>,
    ) -> Vec<RowDelta> {
        let mut by_key: BTreeMap<(String, String), Option<Vec<u8>>> = BTreeMap::new();
        for ((p, c, k), entry) in &self.rows {
            if entry.updated_pos > base
                && unit_owns_entry(unit, p, c, entry.segment_index, entry.is_root)
                && (unit != &UnitId::AccountRoots || self.can_read(account_id, p, now_ms))
            {
                by_key.insert((c.clone(), k.clone()), Some(entry.value.clone()));
            }
        }
        for ((p, c, k), entry) in &self.gone {
            if entry.gone_pos > base
                && unit_owns_entry(unit, p, c, entry.segment_index, entry.is_root)
            {
                by_key.entry((c.clone(), k.clone())).or_insert(None);
            }
        }
        // For AccountRoots, emit additions for newly-granted partitions (and their `through`
        // descendants whose root rows predate `base`!) and removals for partitions this viewer
        // lost access to (via deletion, revoke, leave, or `through` ancestor revocation) with
        // zero §8.4 leakage!
        if unit == &UnitId::AccountRoots {
            for (p, meta) in &self.partitions {
                if let PartitionId::Root { group, root_id } = p
                    && meta.deleted_at_pos.is_some_and(|dp| dp > base)
                    && self
                        .memberships
                        .contains_key(&(p.clone(), account_id.to_owned()))
                {
                    by_key.insert((group.clone(), root_id.clone()), None);
                }
            }
            let effective_dds: Vec<DirectoryDelta> = self
                .dir_log
                .iter()
                .filter(|(pos, acct, _)| *pos > base && acct == account_id)
                .map(|(_, _, d)| d.clone())
                .collect();
            let effective_dds = if effective_dds.is_empty() && !directory_deltas.is_empty() {
                directory_deltas.to_vec()
            } else {
                effective_dds
            };
            for dd in &effective_dds {
                for desc in self.expand_through_descendants(&dd.partition) {
                    if let PartitionId::Root { group, root_id } = desc {
                        let pid = PartitionId::Root {
                            group: group.clone(),
                            root_id: root_id.clone(),
                        };
                        if dd.attached {
                            if self.can_read(account_id, &pid, now_ms)
                                && let Some(entry) =
                                    self.rows.get(&(pid, group.clone(), root_id.clone()))
                            {
                                by_key.insert((group, root_id), Some(entry.value.clone()));
                            }
                        } else if !self.can_read(account_id, &pid, now_ms) {
                            by_key.insert((group, root_id), None);
                        }
                    }
                }
            }
            for p in detached_set {
                for desc in self.expand_through_descendants(p) {
                    if let PartitionId::Root { group, root_id } = desc
                        && !self.can_read(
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
        by_key
            .into_iter()
            .map(|((collection, key), value)| RowDelta {
                collection,
                key,
                value,
            })
            .collect()
    }

    fn bump_position(&mut self) {
        self.position += 1;
        if self.durability_mode == DurabilityModeFlag::SyncArchive {
            self.durable_position = self.position;
        }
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

    fn decide_one(
        &mut self,
        actor: &str,
        now_ms: i64,
        action: &Tier3Action,
    ) -> RefDecision {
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
                    self.bump_position();
                    return RefDecision::refused(reason::MALFORMED, 0);
                };
                if !gs.by_root {
                    self.bump_position();
                    return RefDecision::refused(reason::FORBIDDEN, 0);
                }
                if let Some(parent_group) = &gs.through_parent {
                    match parent_partition {
                        Some(PartitionId::Root { group: pg, .. })
                            if pg == parent_group
                                && self.can_read(actor, parent_partition.as_ref().unwrap(), now_ms) => {}
                        _ => {
                            self.bump_position();
                            return RefDecision::refused(reason::FORBIDDEN, 0);
                        }
                    }
                }
                let p = PartitionId::Root {
                    group: group.clone(),
                    root_id: root_id.clone(),
                };
                if self.partitions.contains_key(&p) {
                    self.bump_position();
                    return RefDecision::refused(reason::EXISTS, 0);
                }
                self.bump_position();
                let pos = self.position;
                self.partitions.insert(
                    p.clone(),
                    PartitionMeta {
                        parent: parent_partition.clone(),
                        deleted_at_pos: None,
                        order_key: pos as i64,
                    },
                );
                self.memberships.insert(
                    (p.clone(), actor.to_owned()),
                    MembershipState {
                        role: Role::Owner,
                        expires_at: None,
                        granted_pos: pos,
                    },
                );
                // Store root row disjointly under `AccountRoots` (`is_root = true`)!
                self.rows.insert(
                    (p.clone(), group.clone(), root_id.clone()),
                    RowEntry {
                        value: root_value.clone(),
                        updated_pos: pos,
                        segment_index: None,
                        is_root: true,
                    },
                );
                let initial_units = self.initial_units_for(&p);
                self.dir_log.push((
                    pos,
                    actor.to_owned(),
                    DirectoryDelta {
                        dir_pos: pos,
                        partition: p,
                        parent_partition: parent_partition.clone(),
                        attached: true,
                        role: Some(Role::Owner),
                        expires_at: None,
                        order_key: pos as i64,
                        initial_units,
                    },
                ));
                RefDecision::accepted(vec![UnitId::AccountRoots], Vec::new(), Vec::new())
            }
            Tier3Action::GrantMember {
                partition,
                target_account,
                role,
                expires_at,
            } => {
                if !self.is_owner(actor, partition, now_ms) {
                    self.bump_position();
                    return RefDecision::refused(reason::FORBIDDEN, 0);
                }
                self.bump_position();
                let pos = self.position;
                self.memberships.insert(
                    (partition.clone(), target_account.clone()),
                    MembershipState {
                        role: *role,
                        expires_at: *expires_at,
                        granted_pos: pos,
                    },
                );
                let (order_key, parent_partition) = self
                    .partitions
                    .get(partition)
                    .map_or((pos as i64, None), |m| (m.order_key, m.parent.clone()));
                let initial_units = self.initial_units_for(partition);
                self.dir_log.push((
                    pos,
                    target_account.clone(),
                    DirectoryDelta {
                        dir_pos: pos,
                        partition: partition.clone(),
                        parent_partition,
                        attached: true,
                        role: Some(*role),
                        expires_at: *expires_at,
                        order_key,
                        initial_units,
                    },
                ));
                RefDecision::accepted(vec![UnitId::AccountRoots], Vec::new(), Vec::new())
            }
            Tier3Action::RevokeMember {
                partition,
                target_account,
            } => {
                if !self.is_owner(actor, partition, now_ms) {
                    self.bump_position();
                    return RefDecision::refused(reason::FORBIDDEN, 0);
                }
                if target_account == actor && self.owner_count(partition, now_ms) <= 1 {
                    self.bump_position();
                    return RefDecision::refused(reason::FORBIDDEN, 0);
                }
                self.bump_position();
                let pos = self.position;
                self.memberships
                    .remove(&(partition.clone(), target_account.clone()));
                self.dir_log.push((
                    pos,
                    target_account.clone(),
                    DirectoryDelta {
                        dir_pos: pos,
                        partition: partition.clone(),
                        parent_partition: None,
                        attached: false,
                        role: None,
                        expires_at: None,
                        order_key: 0,
                        initial_units: Vec::new(),
                    },
                ));
                RefDecision::accepted(Vec::new(), Vec::new(), Vec::new())
            }
            Tier3Action::LeavePartition { partition } => {
                let key = (partition.clone(), actor.to_owned());
                let Some(m) = self.memberships.get(&key).cloned() else {
                    self.bump_position();
                    return RefDecision::refused(reason::MISSING, 0);
                };
                if m.role == Role::Owner && self.owner_count(partition, now_ms) <= 1 {
                    self.bump_position();
                    return RefDecision::refused(reason::FORBIDDEN, 0);
                }
                self.bump_position();
                let pos = self.position;
                self.memberships.remove(&key);
                self.dir_log.push((
                    pos,
                    actor.to_owned(),
                    DirectoryDelta {
                        dir_pos: pos,
                        partition: partition.clone(),
                        parent_partition: None,
                        attached: false,
                        role: None,
                        expires_at: None,
                        order_key: 0,
                        initial_units: Vec::new(),
                    },
                ));
                RefDecision::accepted(Vec::new(), Vec::new(), Vec::new())
            }
            Tier3Action::DeleteRoot { partition } => {
                if !self.is_owner(actor, partition, now_ms) {
                    self.bump_position();
                    return RefDecision::refused(reason::FORBIDDEN, 0);
                }
                self.bump_position();
                let pos = self.position;
                // O(1) tombstone only — ZERO per-member `dir_log` loop!
                if let Some(meta) = self.partitions.get_mut(partition) {
                    meta.deleted_at_pos = Some(pos);
                }
                RefDecision::accepted(vec![UnitId::AccountRoots], Vec::new(), Vec::new())
            }
            Tier3Action::RowWrite {
                partition,
                collection,
                key,
                value,
            } => {
                if !self.can_read(actor, partition, now_ms) {
                    self.bump_position();
                    return RefDecision::refused(reason::FORBIDDEN, 0);
                }
                if self.is_collection_closed(collection) {
                    self.bump_position();
                    return RefDecision::refused(reason::CLOSED_BY_OPERATION, 0);
                }
                self.bump_position();
                let pos = self.position;
                let (written_units, stamps) =
                    self.apply_raw_row_write(partition, collection, key, value.clone(), pos);
                RefDecision::accepted(written_units, stamps, Vec::new())
            }
            Tier3Action::RowOp {
                partition,
                op_bytes,
            } => {
                if !self.can_read(actor, partition, now_ms) {
                    self.bump_position();
                    return RefDecision::refused(reason::FORBIDDEN, 0);
                }
                let Ok(op) = Operation::decode(op_bytes) else {
                    self.bump_position();
                    return RefDecision::refused(reason::MALFORMED, 0);
                };
                if self.is_collection_closed(op.collection()) {
                    self.bump_position();
                    return RefDecision::refused(reason::CLOSED_BY_OPERATION, 0);
                }
                if let Some(rel) = &self.schema.release {
                    if let Err(code) = rel.schema.admit_operation(&op, false) {
                        self.bump_position();
                        return RefDecision::refused(code, 0);
                    }
                    if let Err(code) = enforce_declared_bounds(rel, &op) {
                        self.bump_position();
                        return RefDecision::refused(code, 0);
                    }
                }
                let collection = op.collection().to_owned();
                let key = op.key().to_owned();
                let rkey = (partition.clone(), collection.clone(), key.clone());
                let existing = self
                    .rows
                    .get(&rkey)
                    .and_then(|e| Row::decode(&e.value).ok());
                let next_val = match op {
                    Operation::Add { row, .. } => {
                        if existing.is_some() {
                            self.bump_position();
                            return RefDecision::refused(reason::EXISTS, 0);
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
                            self.bump_position();
                            return RefDecision::refused(reason::MISSING, 0);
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
                self.bump_position();
                let pos = self.position;
                let (written_units, stamps) =
                    self.apply_raw_row_write(partition, &collection, &key, next_val, pos);
                RefDecision::accepted(written_units, stamps, Vec::new())
            }
            Tier3Action::ConditionalBackfill {
                partition,
                collection,
                key,
                field_number,
                monotonic_i64,
            } => {
                // Conditional monotonic update (`LLP 5000.007 D4` Tier 3): never moves a
                // maintained field backwards even if a newer live message already committed!
                let rkey = (partition.clone(), collection.clone(), key.clone());
                let Some(existing) = self.rows.get(&rkey).cloned() else {
                    self.bump_position();
                    return RefDecision::refused(reason::MISSING, 0);
                };
                let mut row = Row::decode(&existing.value).unwrap_or_default();
                let cur_val = match row.fields.get(field_number) {
                    Some(FieldValue::Int(v)) => Some(*v),
                    _ => None,
                };
                let new_val = cur_val.map_or(*monotonic_i64, |c| c.max(*monotonic_i64));
                self.bump_position();
                let pos = self.position;
                row.fields.insert(*field_number, FieldValue::Int(new_val));
                let encoded = row.encode();
                if let Some(entry) = self.rows.get_mut(&rkey) {
                    entry.value = encoded;
                    entry.updated_pos = pos;
                }
                if let Some(meta) = self.partitions.get_mut(partition) {
                    meta.order_key = meta.order_key.max(new_val);
                }
                let unit = if existing.is_root {
                    UnitId::AccountRoots
                } else {
                    match existing.segment_index {
                        Some(seg) => UnitId::Segment {
                            partition: partition.clone(),
                            collection: collection.clone(),
                            segment_index: seg,
                        },
                        None => UnitId::PartitionEager(partition.clone()),
                    }
                };
                RefDecision::accepted(vec![unit], vec![(*field_number, new_val)], Vec::new())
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
                    self.bump_position();
                    return RefDecision::refused(reason::UNKNOWN_OP, 0);
                };
                if partitions.len() != op.partition_count as usize {
                    self.bump_position();
                    return RefDecision::refused(reason::BAD_OP_ARGS, 0);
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
                    self.bump_position();
                    return RefDecision::refused(reason::FORBIDDEN, 0);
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
                let snap = RefOpSnapshot {
                    srv: self,
                    actor,
                    now_ms,
                    partitions,
                };
                match eval_closed_form(&op, &ctx, &snap) {
                    OpEvalOutcome::Refused {
                        reason: code,
                        app_reason,
                    } => {
                        self.bump_position();
                        RefDecision::refused(code, app_reason)
                    }
                    OpEvalOutcome::NotHeld => {
                        self.bump_position();
                        RefDecision::refused(reason::MISSING, 0)
                    }
                    OpEvalOutcome::Unchanged => {
                        self.bump_position();
                        RefDecision::accepted(Vec::new(), Vec::new(), Vec::new())
                    }
                    OpEvalOutcome::Changed(mutations) => {
                        // Validate all mutated rows against declared FieldBounds BEFORE mutating!
                        if let Some(rel) = &self.schema.release {
                            for m in &mutations {
                                if let Some(ref row) = m.value
                                    && let Err(code) =
                                        enforce_declared_bounds_on_row(rel, &m.collection, row)
                                {
                                    self.bump_position();
                                    return RefDecision::refused(code, 0);
                                }
                            }
                        }
                        self.bump_position();
                        let pos = self.position;
                        let mut written_units = Vec::new();
                        let mut server_stamps = Vec::new();
                        let mut resolved_writes = Vec::with_capacity(mutations.len());
                        for m in mutations {
                            let target_p = &partitions[m.partition_idx as usize];
                            let encoded = m.value.as_ref().map(Row::encode);
                            let (wu, st) = self.apply_raw_row_write(
                                target_p,
                                &m.collection,
                                &m.key,
                                encoded.clone(),
                                pos,
                            );
                            for u in wu {
                                if !written_units.contains(&u) {
                                    written_units.push(u);
                                }
                            }
                            server_stamps.extend(st);
                            resolved_writes.push(ResolvedRowWrite {
                                partition: target_p.clone(),
                                collection: m.collection,
                                key: m.key,
                                value: encoded,
                            });
                        }
                        RefDecision::accepted(written_units, server_stamps, resolved_writes)
                    }
                }
            }
        }
    }

    fn apply_raw_row_write(
        &mut self,
        partition: &PartitionId,
        collection: &str,
        key: &str,
        value: Option<Vec<u8>>,
        pos: u64,
    ) -> (Vec<UnitId>, Vec<(u32, i64)>) {
        let rkey = (partition.clone(), collection.to_owned(), key.to_owned());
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
                let seg_idx = if is_root {
                    None
                } else if let Some(cfg) = lazy_cfg {
                    if let Some(existing) = self.rows.get(&rkey) {
                        existing.segment_index
                    } else {
                        let tail_key = (partition.clone(), collection.to_owned());
                        let mut seg = self.active_segments.get(&tail_key).copied().unwrap_or(0);
                        let (count, cur_bytes) = self
                            .segment_stats
                            .get(&(partition.clone(), collection.to_owned(), seg))
                            .copied()
                            .unwrap_or((0, 0));
                        // Append-only segment roll-over: seals old `seg` without moving ANY row!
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
                        Some(seg)
                    }
                } else {
                    None
                };
                self.gone.remove(&rkey);
                self.rows.insert(
                    rkey,
                    RowEntry {
                        value: bytes.clone(),
                        updated_pos: pos,
                        segment_index: seg_idx,
                        is_root,
                    },
                );
                let unit = if is_root {
                    UnitId::AccountRoots
                } else if let Some(s) = seg_idx {
                    UnitId::Segment {
                        partition: partition.clone(),
                        collection: collection.to_owned(),
                        segment_index: s,
                    }
                } else {
                    UnitId::PartitionEager(partition.clone())
                };
                written_units.push(unit);

                // Update server-maintained root fields (`latest = max(...)`) inside same decision!
                if let PartitionId::Root { group, root_id } = partition
                    && let Some(gs) = self.schema.groups.get(group).cloned()
                {
                    for mf in &gs.maintained_root_fields {
                        if mf.source_collection == collection
                            && let Ok(src_row) = Row::decode(&bytes)
                            && let Some(FieldValue::Int(val)) =
                                src_row.fields.get(&mf.source_field_number)
                        {
                            let root_rkey = (partition.clone(), group.clone(), root_id.clone());
                            if let Some(root_entry) = self.rows.get_mut(&root_rkey) {
                                let mut rrow =
                                    Row::decode(&root_entry.value).unwrap_or_default();
                                let cur = match rrow.fields.get(&mf.root_field_number) {
                                    Some(FieldValue::Int(v)) => *v,
                                    _ => i64::MIN,
                                };
                                let next_v = cur.max(*val);
                                rrow.fields
                                    .insert(mf.root_field_number, FieldValue::Int(next_v));
                                root_entry.value = rrow.encode();
                                root_entry.updated_pos = pos;
                                if let Some(meta) = self.partitions.get_mut(partition) {
                                    meta.order_key = meta.order_key.max(next_v);
                                }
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
                let prev = self.rows.remove(&rkey);
                let (seg, was_root) = match prev {
                    Some(e) => (e.segment_index, e.is_root),
                    None => (None, is_root),
                };
                self.gone.insert(
                    rkey,
                    GoneEntry {
                        gone_pos: pos,
                        segment_index: seg,
                        is_root: was_root,
                    },
                );
                let unit = if was_root {
                    UnitId::AccountRoots
                } else if let Some(s) = seg {
                    UnitId::Segment {
                        partition: partition.clone(),
                        collection: collection.to_owned(),
                        segment_index: s,
                    }
                } else {
                    UnitId::PartitionEager(partition.clone())
                };
                written_units.push(unit);
            }
        }
        (written_units, server_stamps)
    }

    fn owner_count(&self, partition: &PartitionId, now_ms: i64) -> usize {
        self.memberships
            .iter()
            .filter(|((p, _), m)| {
                p == partition
                    && m.role == Role::Owner
                    && m.expires_at.is_none_or(|exp| now_ms < exp)
            })
            .count()
    }
}

fn unit_owns_entry(
    unit: &UnitId,
    partition: &PartitionId,
    collection: &str,
    segment_index: Option<u32>,
    is_root: bool,
) -> bool {
    match unit {
        UnitId::AccountRoots => is_root,
        UnitId::PartitionEager(p) => p == partition && !is_root && segment_index.is_none(),
        UnitId::Segment {
            partition: sp,
            collection: sc,
            segment_index: sidx,
        } => sp == partition && sc == collection && !is_root && segment_index == Some(*sidx),
    }
}
