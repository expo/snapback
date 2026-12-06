//! Pure-Rust deterministic Tier-3 reference server (`LLP 5000` §8.2).
//!
//! Zero SQL, zero system clock, zero randomness: every reply is a pure function
//! of the sequence of `(account_id, now_ms, request)` calls and explicit restores.
//! `Tier3SqlServer` is held to this reference byte-for-byte through the exact same
//! `Tier3SyncRequest` / `Tier3SyncReply` door!
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000#82-the-wire-is-a-function-and-the-server-equals-a-reference — pure-Rust reference server with zero SQL/clock/randomness
use std::collections::{BTreeMap, BTreeSet};

use snapback6_wire::{Chain, Installation, genesis_chain, next_chain, reason};

use crate::types::{
    DirectoryDelta, PartitionId, Role, RowDelta, SeededFault, StagedPage, Tier3Action,
    Tier3Outcome, Tier3Refusal, Tier3Schema, Tier3SyncReply, Tier3SyncRequest, Tier3SyncResponse,
    UnitDelta, UnitId,
};

#[derive(Clone, Debug)]
struct PartitionMeta {
    parent: Option<PartitionId>,
    deleted_at_pos: Option<u64>,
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
    segment_index: Option<u32>,
}

#[derive(Clone, Debug)]
struct GoneEntry {
    gone_pos: u64,
    segment_index: Option<u32>,
}

#[derive(Clone, Debug)]
struct InstallationState {
    account_id: String,
    frontier: u64,
    chain: Chain,
    verdicts: BTreeMap<u64, Tier3Outcome>,
    /// Per-unit staged pagination cursor: `unit -> (target_cut, next_page_index)`.
    staging_progress: BTreeMap<UnitId, (u64, u32)>,
}

#[derive(Clone, Debug)]
struct SnapshotPoint {
    position: u64,
    partitions: BTreeMap<PartitionId, PartitionMeta>,
    memberships: BTreeMap<(PartitionId, String), MembershipState>,
    dir_log: Vec<(u64, String, DirectoryDelta)>,
    rows: BTreeMap<(PartitionId, String, String), RowEntry>,
    gone: BTreeMap<(PartitionId, String, String), GoneEntry>,
    active_segments: BTreeMap<(PartitionId, String), u32>,
    segment_counts: BTreeMap<(PartitionId, String, u32), usize>,
}

#[derive(Clone, Debug)]
pub struct ReferenceTier3Server {
    schema: Tier3Schema,
    incarnation: u64,
    position: u64,
    durable_position: u64,
    sync_durable: bool,
    partitions: BTreeMap<PartitionId, PartitionMeta>,
    memberships: BTreeMap<(PartitionId, String), MembershipState>,
    dir_log: Vec<(u64, String, DirectoryDelta)>,
    rows: BTreeMap<(PartitionId, String, String), RowEntry>,
    gone: BTreeMap<(PartitionId, String, String), GoneEntry>,
    /// `(partition, lazy_collection) -> current active tail segment index`.
    active_segments: BTreeMap<(PartitionId, String), u32>,
    /// `(partition, lazy_collection, seg_idx) -> number of rows ever allocated in segment`.
    segment_counts: BTreeMap<(PartitionId, String, u32), usize>,
    installations: BTreeMap<Installation, InstallationState>,
    history: BTreeMap<u64, SnapshotPoint>,
    pub seeded_fault: SeededFault,
}

impl ReferenceTier3Server {
    pub fn new(schema: Tier3Schema, incarnation: u64, sync_durable: bool) -> Self {
        let mut s = Self {
            schema,
            incarnation,
            position: 0,
            durable_position: 0,
            sync_durable,
            partitions: BTreeMap::new(),
            memberships: BTreeMap::new(),
            dir_log: Vec::new(),
            rows: BTreeMap::new(),
            gone: BTreeMap::new(),
            active_segments: BTreeMap::new(),
            segment_counts: BTreeMap::new(),
            installations: BTreeMap::new(),
            history: BTreeMap::new(),
            seeded_fault: SeededFault::None,
        };
        s.partitions.insert(
            PartitionId::Everyone,
            PartitionMeta {
                parent: None,
                deleted_at_pos: None,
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
        self.durable_position
    }

    pub fn advance_durable(&mut self, pos: u64) {
        self.durable_position = self.durable_position.max(pos.min(self.position));
    }

    pub fn register_installation(&mut self, account_id: &str, installation: Installation) -> u64 {
        let acct_part = PartitionId::Account(account_id.to_owned());
        self.partitions.entry(acct_part.clone()).or_insert(PartitionMeta {
            parent: None,
            deleted_at_pos: None,
        });
        self.memberships
            .entry((acct_part, account_id.to_owned()))
            .or_insert(MembershipState {
                role: Role::Owner,
                expires_at: None,
                granted_pos: 0,
            });
        self.installations
            .entry(installation)
            .or_insert_with(|| InstallationState {
                account_id: account_id.to_owned(),
                frontier: 0,
                chain: genesis_chain(&installation, self.incarnation),
                verdicts: BTreeMap::new(),
                staging_progress: BTreeMap::new(),
            });
        self.incarnation
    }

    /// Restore server state back to `target_pos` (must be >= `durable_position` unless forced)
    /// and mint `new_incarnation` (must differ from current incarnation unless `P13ReuseIncarnation` fault).
    pub fn restore(&mut self, target_pos: u64, new_incarnation: u64) -> Result<(), String> {
        let snap = self
            .history
            .get(&target_pos)
            .cloned()
            .ok_or_else(|| format!("unknown restore position {target_pos}"))?;
        let inc = if self.seeded_fault == SeededFault::P13ReuseIncarnation {
            self.incarnation
        } else {
            if new_incarnation == 0 || new_incarnation == self.incarnation {
                return Err("restore requires strictly new non-zero incarnation".into());
            }
            new_incarnation
        };
        self.incarnation = inc;
        self.position = snap.position;
        self.durable_position = snap.position;
        self.partitions = snap.partitions;
        self.memberships = snap.memberships;
        self.dir_log = snap.dir_log;
        self.rows = snap.rows;
        self.gone = snap.gone;
        self.active_segments = snap.active_segments;
        self.segment_counts = snap.segment_counts;
        self.installations.clear();
        self.history.retain(|&p, _| p <= target_pos);
        Ok(())
    }

    fn record_history(&mut self) {
        self.history.insert(
            self.position,
            SnapshotPoint {
                position: self.position,
                partitions: self.partitions.clone(),
                memberships: self.memberships.clone(),
                dir_log: self.dir_log.clone(),
                rows: self.rows.clone(),
                gone: self.gone.clone(),
                active_segments: self.active_segments.clone(),
                segment_counts: self.segment_counts.clone(),
            },
        );
    }

    /// Check whether `account_id` can read `partition` at `now_ms`, honoring:
    /// - `Everyone` readable by all
    /// - `Account(a)` readable by `a`
    /// - `Root` direct membership (unexpired) OR `through` parent inheritance (`LLP 5000` §2.3)
    pub fn can_read(&self, account_id: &str, partition: &PartitionId, now_ms: i64) -> bool {
        match partition {
            PartitionId::Everyone => true,
            PartitionId::Account(owner) => owner == account_id,
            PartitionId::Root { .. } => {
                let Some(meta) = self.partitions.get(partition) else {
                    return false;
                };
                if meta.deleted_at_pos.is_some() {
                    return false;
                }
                if let Some(m) = self.memberships.get(&(partition.clone(), account_id.to_owned()))
                    && m.expires_at.is_none_or(|exp| now_ms < exp)
                {
                    return true;
                }
                if let Some(ref parent) = meta.parent {
                    return self.can_read(account_id, parent, now_ms);
                }
                false
            }
        }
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
                if let Some(m) = self.memberships.get(&(partition.clone(), account_id.to_owned()))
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
        self.memberships
            .iter()
            .filter(|((p, _), m)| {
                p == partition
                    && m.role == Role::Owner
                    && m.expires_at.is_none_or(|exp| now_ms < exp)
            })
            .count()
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

    /// Return the exact server rows belonging to `unit` at the current position (for oracle P7 checks!).
    pub fn snapshot_unit_rows(&self, unit: &UnitId) -> BTreeMap<(String, String), Vec<u8>> {
        let mut out = BTreeMap::new();
        match unit {
            UnitId::AccountRoots => {}
            UnitId::PartitionEager(p) => {
                for ((rp, coll, key), entry) in &self.rows {
                    if rp == p && entry.segment_index.is_none() {
                        out.insert((coll.clone(), key.clone()), entry.value.clone());
                    }
                }
            }
            UnitId::Segment {
                partition,
                collection,
                segment_index,
            } => {
                for ((rp, coll, key), entry) in &self.rows {
                    if rp == partition
                        && coll == collection
                        && entry.segment_index == Some(*segment_index)
                    {
                        out.insert((coll.clone(), key.clone()), entry.value.clone());
                    }
                }
            }
        }
        out
    }

    /// Handle one sync request deterministically at explicit `(account_id, now_ms)`.
    pub fn handle_sync(
        &mut self,
        account_id: &str,
        now_ms: i64,
        req: &Tier3SyncRequest,
    ) -> Tier3SyncReply {
        if req.incarnation != self.incarnation {
            return Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
                server_incarnation: self.incarnation,
            });
        }
        let Some(inst) = self.installations.get(&req.installation).cloned() else {
            return Tier3SyncReply::Refused(Tier3Refusal::Unauthorized);
        };
        if inst.account_id != account_id {
            return Tier3SyncReply::Refused(Tier3Refusal::Unauthorized);
        }
        if req.base > self.position {
            return Tier3SyncReply::Refused(Tier3Refusal::WrongBase);
        }

        // Detect copied store (P14): client sends a chain at `first_number - 1` or overlapping
        // already-decided actions whose chain diverges from the server's chain!
        let expected_prev_chain = if req.first_number <= 1 {
            genesis_chain(&req.installation, self.incarnation)
        } else if let Some(prev) = inst.verdicts.get(&(req.first_number - 1)) {
            prev.chain
        } else {
            return Tier3SyncReply::Refused(Tier3Refusal::WrongBase);
        };

        // Check whether client's starting chain matches the server's chain at `first_number - 1`.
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
        if diverged || (req.actions.is_empty() && req.first_number == inst.frontier + 1 && req.chain != inst.chain) {
            return Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                server_frontier: inst.frontier,
                server_chain: inst.chain,
                matched_verdicts,
            });
        }

        // Decide each submitted action in strict number order.
        let mut frontier = inst.frontier;
        let mut chain = inst.chain;
        let mut verdicts = inst.verdicts;
        let mut staging_progress = inst.staging_progress;
        let mut outcomes = Vec::new();

        for (idx, sub) in req.actions.iter().enumerate() {
            let num = req.first_number + idx as u64;
            if num <= frontier {
                if let Some(v) = verdicts.get(&num) {
                    outcomes.push(v.clone());
                }
                continue;
            }
            if num != frontier + 1 {
                return Tier3SyncReply::Refused(Tier3Refusal::WrongBase);
            }
            let op_bytes = sub.action.encode();
            let next_c = next_chain(&chain, &sub.salt, &op_bytes);
            let next_pos = self.position + 1;
            let (accepted, code) = self.apply_action(account_id, now_ms, next_pos, &sub.action);
            self.position = next_pos;
            if self.sync_durable {
                self.durable_position = next_pos;
            }
            self.record_history();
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

        // Release any units explicitly requested.
        for u in &req.want_release {
            staging_progress.remove(u);
        }

        // Compute directory deltas since `req.base` for `account_id`.
        let mut directory_deltas = Vec::new();
        for (pos, acct, delta) in &self.dir_log {
            if acct == account_id && *pos > req.base {
                if self.seeded_fault == SeededFault::P12DelayDetach && !delta.attached {
                    continue;
                }
                directory_deltas.push(delta.clone());
            }
        }

        // Determine detached partitions among currently attached units (`P12`).
        let mut detached_set = BTreeSet::new();
        for u in &req.attached_units {
            if let Some(p) = u.partition()
                && !self.can_read(account_id, p, now_ms)
                && self.seeded_fault != SeededFault::P12DelayDetach
            {
                detached_set.insert(p.clone());
            }
        }
        let detached_partitions: Vec<PartitionId> = detached_set.iter().cloned().collect();

        // Compute unit deltas for attached (and still-readable) units at `self.position` (single cut!).
        let mut unit_deltas = Vec::new();
        let mut attached_set: BTreeSet<UnitId> = req.attached_units.iter().cloned().collect();
        for rel in &req.want_release {
            attached_set.remove(rel);
        }

        for unit in &attached_set {
            if let Some(p) = unit.partition()
                && (detached_set.contains(p) || !self.can_read(account_id, p, now_ms))
            {
                continue;
            }
            let rows = self.collect_unit_delta(unit, req.base);
            if !rows.is_empty() {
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

        // Bounded staged pages for `want_attach` units (`P15`).
        let page_limit = req.page_rows_limit.max(1);
        let mut staged_pages = Vec::new();
        for unit in &req.want_attach {
            if let Some(p) = unit.partition()
                && !self.can_read(account_id, p, now_ms)
            {
                continue;
            }
            let all_rows: Vec<(String, String, Vec<u8>)> = self
                .snapshot_unit_rows(unit)
                .into_iter()
                .map(|((c, k), v)| (c, k, v))
                .collect();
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
            InstallationState {
                account_id: account_id.to_owned(),
                frontier,
                chain,
                verdicts,
                staging_progress,
            },
        );

        Tier3SyncReply::Ok(Tier3SyncResponse {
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
        })
    }

    fn collect_unit_delta(&self, unit: &UnitId, base: u64) -> Vec<RowDelta> {
        let mut out = Vec::new();
        match unit {
            UnitId::AccountRoots => {}
            UnitId::PartitionEager(p) => {
                for ((rp, coll, key), entry) in &self.rows {
                    if rp == p && entry.segment_index.is_none() && entry.updated_pos > base {
                        out.push(RowDelta {
                            collection: coll.clone(),
                            key: key.clone(),
                            value: Some(entry.value.clone()),
                        });
                    }
                }
                if base > 0 {
                    for ((rp, coll, key), g) in &self.gone {
                        if rp == p && g.segment_index.is_none() && g.gone_pos > base {
                            out.push(RowDelta {
                                collection: coll.clone(),
                                key: key.clone(),
                                value: None,
                            });
                        }
                    }
                }
            }
            UnitId::Segment {
                partition,
                collection,
                segment_index,
            } => {
                for ((rp, coll, key), entry) in &self.rows {
                    if rp == partition
                        && coll == collection
                        && entry.segment_index == Some(*segment_index)
                        && entry.updated_pos > base
                    {
                        out.push(RowDelta {
                            collection: coll.clone(),
                            key: key.clone(),
                            value: Some(entry.value.clone()),
                        });
                    }
                }
                if base > 0 {
                    for ((rp, coll, key), g) in &self.gone {
                        if rp == partition
                            && coll == collection
                            && g.segment_index == Some(*segment_index)
                            && g.gone_pos > base
                        {
                            out.push(RowDelta {
                                collection: coll.clone(),
                                key: key.clone(),
                                value: None,
                            });
                        }
                    }
                }
            }
        }
        out
    }

    fn apply_action(
        &mut self,
        actor: &str,
        now_ms: i64,
        pos: u64,
        action: &Tier3Action,
    ) -> (bool, u8) {
        match action {
            Tier3Action::CreateRoot {
                group,
                root_id,
                parent_partition,
                root_value,
            } => {
                let Some(gspec) = self.schema.groups.get(group).cloned() else {
                    return (false, reason::MALFORMED);
                };
                if !gspec.by_root {
                    return (false, reason::MALFORMED);
                }
                if let Some(ref want_parent) = gspec.through_parent {
                    let Some(parent_p) = parent_partition else {
                        return (false, reason::MALFORMED);
                    };
                    let PartitionId::Root { group: pg, .. } = parent_p else {
                        return (false, reason::MALFORMED);
                    };
                    if pg != want_parent || !self.can_read(actor, parent_p, now_ms) {
                        return (false, reason::FORBIDDEN);
                    }
                }
                let part = PartitionId::Root {
                    group: group.clone(),
                    root_id: root_id.clone(),
                };
                if self.partitions.contains_key(&part) {
                    return (false, reason::EXISTS);
                }
                self.partitions.insert(
                    part.clone(),
                    PartitionMeta {
                        parent: parent_partition.clone(),
                        deleted_at_pos: None,
                    },
                );
                self.memberships.insert(
                    (part.clone(), actor.to_owned()),
                    MembershipState {
                        role: Role::Owner,
                        expires_at: None,
                        granted_pos: pos,
                    },
                );
                self.rows.insert(
                    (part.clone(), group.clone(), root_id.clone()),
                    RowEntry {
                        value: root_value.clone(),
                        updated_pos: pos,
                        segment_index: None,
                    },
                );
                let init_units = self.initial_units_for_partition(&part);
                self.dir_log.push((
                    pos,
                    actor.to_owned(),
                    DirectoryDelta {
                        dir_pos: pos,
                        partition: part,
                        attached: true,
                        role: Some(Role::Owner),
                        expires_at: None,
                        initial_units: init_units,
                    },
                ));
                (true, 0)
            }
            Tier3Action::GrantMember {
                partition,
                target_account,
                role,
                expires_at,
            } => {
                if !self.is_owner(actor, partition, now_ms) {
                    return (false, reason::FORBIDDEN);
                }
                self.memberships.insert(
                    (partition.clone(), target_account.clone()),
                    MembershipState {
                        role: *role,
                        expires_at: *expires_at,
                        granted_pos: pos,
                    },
                );
                let init_units = self.initial_units_for_partition(partition);
                self.dir_log.push((
                    pos,
                    target_account.clone(),
                    DirectoryDelta {
                        dir_pos: pos,
                        partition: partition.clone(),
                        attached: true,
                        role: Some(*role),
                        expires_at: *expires_at,
                        initial_units: init_units,
                    },
                ));
                (true, 0)
            }
            Tier3Action::RevokeMember {
                partition,
                target_account,
            } => {
                if !self.is_owner(actor, partition, now_ms) {
                    return (false, reason::FORBIDDEN);
                }
                let Some(existing) = self
                    .memberships
                    .get(&(partition.clone(), target_account.clone()))
                else {
                    return (false, reason::MISSING);
                };
                // Last-owner guard (`LLP 5000` §2.3)!
                if existing.role == Role::Owner && self.owner_count(partition, now_ms) <= 1 {
                    return (false, reason::FORBIDDEN);
                }
                self.memberships
                    .remove(&(partition.clone(), target_account.clone()));
                self.dir_log.push((
                    pos,
                    target_account.clone(),
                    DirectoryDelta {
                        dir_pos: pos,
                        partition: partition.clone(),
                        attached: false,
                        role: None,
                        expires_at: None,
                        initial_units: Vec::new(),
                    },
                ));
                (true, 0)
            }
            Tier3Action::LeavePartition { partition } => {
                let Some(existing) = self.memberships.get(&(partition.clone(), actor.to_owned())) else {
                    return (false, reason::MISSING);
                };
                if existing.role == Role::Owner && self.owner_count(partition, now_ms) <= 1 {
                    return (false, reason::FORBIDDEN);
                }
                self.memberships.remove(&(partition.clone(), actor.to_owned()));
                self.dir_log.push((
                    pos,
                    actor.to_owned(),
                    DirectoryDelta {
                        dir_pos: pos,
                        partition: partition.clone(),
                        attached: false,
                        role: None,
                        expires_at: None,
                        initial_units: Vec::new(),
                    },
                ));
                (true, 0)
            }
            Tier3Action::DeleteRoot { partition } => {
                // O(1) root deletion (`LLP 5000` §2.3): tombstone partition metadata and emit detach.
                if !self.is_owner(actor, partition, now_ms) {
                    return (false, reason::FORBIDDEN);
                }
                if let Some(meta) = self.partitions.get_mut(partition) {
                    meta.deleted_at_pos = Some(pos);
                }
                let members: Vec<String> = self
                    .memberships
                    .keys()
                    .filter(|(p, _)| p == partition)
                    .map(|(_, a)| a.clone())
                    .collect();
                for acct in members {
                    self.memberships.remove(&(partition.clone(), acct.clone()));
                    self.dir_log.push((
                        pos,
                        acct,
                        DirectoryDelta {
                            dir_pos: pos,
                            partition: partition.clone(),
                            attached: false,
                            role: None,
                            expires_at: None,
                            initial_units: Vec::new(),
                        },
                    ));
                }
                (true, 0)
            }
            Tier3Action::RowWrite {
                partition,
                collection,
                key,
                value,
            } => {
                if !self.can_read(actor, partition, now_ms) {
                    return (false, reason::FORBIDDEN);
                }
                let seg_idx = if let Some((_, cap)) = self.lazy_config(partition, collection) {
                    if let Some(existing) =
                        self.rows.get(&(partition.clone(), collection.clone(), key.clone()))
                    {
                        existing.segment_index
                    } else {
                        let cur_seg = *self
                            .active_segments
                            .entry((partition.clone(), collection.clone()))
                            .or_insert(0);
                        let cur_count = *self
                            .segment_counts
                            .entry((partition.clone(), collection.clone(), cur_seg))
                            .or_insert(0);
                        let chosen = if cur_count >= cap {
                            let next_seg = cur_seg + 1;
                            self.active_segments
                                .insert((partition.clone(), collection.clone()), next_seg);
                            next_seg
                        } else {
                            cur_seg
                        };
                        *self
                            .segment_counts
                            .entry((partition.clone(), collection.clone(), chosen))
                            .or_insert(0) += 1;
                        Some(chosen)
                    }
                } else {
                    None
                };

                match value {
                    Some(bytes) => {
                        self.gone
                            .remove(&(partition.clone(), collection.clone(), key.clone()));
                        self.rows.insert(
                            (partition.clone(), collection.clone(), key.clone()),
                            RowEntry {
                                value: bytes.clone(),
                                updated_pos: pos,
                                segment_index: seg_idx,
                            },
                        );
                    }
                    None => {
                        let old_seg = self
                            .rows
                            .remove(&(partition.clone(), collection.clone(), key.clone()))
                            .and_then(|e| e.segment_index)
                            .or(seg_idx);
                        self.gone.insert(
                            (partition.clone(), collection.clone(), key.clone()),
                            GoneEntry {
                                gone_pos: pos,
                                segment_index: old_seg,
                            },
                        );
                    }
                }
                (true, 0)
            }
        }
    }
}
