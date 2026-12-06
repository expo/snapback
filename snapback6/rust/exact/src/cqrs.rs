//! Materialized-store CQRS engine for Tier-3 sync drivers over Exact3's protocol-free
//! `port::v1_preview` (`Exact3` LLP 1203.004 D2).
//!
//! Enforces every soundness invariant verified for sparse base-image undo:
//! - Fixed-width 42-byte undo key `base/<col_be4>/<sha256(key)>` (or 47-byte epoch-scoped
//!   `base/<epoch_be4>/<col_be4>/<sha256(key)>` + `O(1)` `base_epoch/<col_be4>` pointer during
//!   `StageEdit::Publish` flips).
//! - Exact state invariant: when `predicted_ops(C, K)` is empty, no base record exists and
//!   `live == confirmed`; when non-empty, `base` holds `(shape, version, ConfirmedBase::{Present,
//!   Absent, Unheld})` and `live == replay(base, predicted_ops in outbox order)`.
//! - Server confirmations carry an `applied_through_op_id` watermark so settled ops are never
//!   double-replayed onto counters or appends.
//! - Multi-action refusal replays all surviving `predicted_ops` over `base` rather than wiping
//!   later pending actions on the same key.
//! - `fits_batch_budget` pre-check with `NoLocalPrediction` fallback and a per-key causal barrier.
//! - Post-`Replace(Page)` unconditional sibling `Put`/`Remove` reconciliation in the same batch.
//! - `Mark(Hole)` light-batch chunking (`<= 4,096 B`) transitioning covered bases to `Unheld`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use snapback6_wire::sha256;

/// Default Exact3 `MAX_BATCH_BYTES` (4 MiB).
pub const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;
/// Exact3 light-batch cap whenever a batch carries `DeltaEdit::Mark(Hole)`.
pub const MAX_HOLE_BATCH_BYTES: usize = 4096;

pub type CollectionId = u32;

/// Fixed 42-byte sparse base-image undo key: `"base/" (5) + col_be4 (4) + "/" (1) + sha256(key) (32)`.
pub fn sparse_base_key(collection: CollectionId, primary_key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(42);
    out.extend_from_slice(b"base/");
    out.extend_from_slice(&collection.to_be_bytes());
    out.push(b'/');
    out.extend_from_slice(&sha256(primary_key));
    debug_assert_eq!(out.len(), 42);
    out
}

/// Fixed 47-byte epoch-scoped sparse base-image key for `O(1)` `StageEdit::Publish` swaps:
/// `"base/" (5) + epoch_be4 (4) + "/" (1) + col_be4 (4) + "/" (1) + sha256(key) (32)`.
pub fn epoch_base_key(epoch: u32, collection: CollectionId, primary_key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(47);
    out.extend_from_slice(b"base/");
    out.extend_from_slice(&epoch.to_be_bytes());
    out.push(b'/');
    out.extend_from_slice(&collection.to_be_bytes());
    out.push(b'/');
    out.extend_from_slice(&sha256(primary_key));
    debug_assert_eq!(out.len(), 47);
    out
}

/// Fixed 15-byte `O(1)` epoch pointer record updated atomically inside `StageEdit::Publish`.
pub fn base_epoch_pointer_key(collection: CollectionId) -> Vec<u8> {
    let mut out = Vec::with_capacity(15);
    out.extend_from_slice(b"base_epoch/");
    out.extend_from_slice(&collection.to_be_bytes());
    debug_assert_eq!(out.len(), 15);
    out
}

/// Confirmed pre-overlay state for one key, tagged with `(shape, version)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmedBase {
    Present(Vec<u8>),
    Absent,
    Unheld,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaggedBaseRecord {
    pub shape: u32,
    pub version: u32,
    pub state: ConfirmedBase,
}

impl TaggedBaseRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16);
        out.extend_from_slice(&self.shape.to_be_bytes());
        out.extend_from_slice(&self.version.to_be_bytes());
        match &self.state {
            ConfirmedBase::Absent => out.push(0),
            ConfirmedBase::Unheld => out.push(1),
            ConfirmedBase::Present(bytes) => {
                out.push(2);
                out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                out.extend_from_slice(bytes);
            }
        }
        out
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 9 {
            return Err("truncated base record".into());
        }
        let shape = u32::from_be_bytes(bytes[0..4].try_into().unwrap());
        let version = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        let tag = bytes[8];
        bytes = &bytes[9..];
        let state = match tag {
            0 if bytes.is_empty() => ConfirmedBase::Absent,
            1 if bytes.is_empty() => ConfirmedBase::Unheld,
            2 if bytes.len() >= 4 => {
                let len = u32::from_be_bytes(bytes[0..4].try_into().unwrap()) as usize;
                if bytes.len() != 4 + len {
                    return Err("base record length mismatch".into());
                }
                ConfirmedBase::Present(bytes[4..].to_vec())
            }
            _ => return Err("invalid base record tag".into()),
        };
        Ok(Self {
            shape,
            version,
            state,
        })
    }
}

/// Deterministic, replayable client mutation stored in the outbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayableOp {
    Put(Vec<u8>),
    Delete,
    /// Deterministic integer delta over an 8-byte little-endian counter row (proves watermarked
    /// replay never double-counts!).
    AddCounter(i64),
}

impl ReplayableOp {
    pub fn apply(&self, current: Option<&[u8]>) -> Option<Vec<u8>> {
        match self {
            Self::Put(bytes) => Some(bytes.clone()),
            Self::Delete => None,
            Self::AddCounter(delta) => {
                let base = current
                    .and_then(|b| b.try_into().ok())
                    .map(i64::from_le_bytes)
                    .unwrap_or(0);
                Some(base.saturating_add(*delta).to_le_bytes().to_vec())
            }
        }
    }

    pub fn approx_bytes(&self) -> usize {
        match self {
            Self::Put(b) => 32 + b.len(),
            Self::Delete => 32,
            Self::AddCounter(_) => 40,
        }
    }
}

/// Whether an admitted pending action was optimistically materialized into live rows or held
/// strictly in the durable outbox with zero live mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredictionMode {
    Predicted,
    NoLocalPrediction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingAction {
    pub op_id: u64,
    pub collection: CollectionId,
    pub key: String,
    pub op: ReplayableOp,
    pub mode: PredictionMode,
}

/// One atomic store-mutation plan emitted by [`MaterializedCqrsEngine`] for `Exact3PreviewPort`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CqrsBatchPlan {
    pub live_puts: Vec<(CollectionId, String, Vec<u8>)>,
    pub live_removes: Vec<(CollectionId, String)>,
    pub record_puts: Vec<(Vec<u8>, Vec<u8>)>,
    pub record_deletes: Vec<Vec<u8>>,
}

/// Staged `O(1)` base-epoch flip plan emitted for `StageEdit::Publish`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedPublishPlan {
    pub next_epoch: u32,
    /// Sequenced batches writing rebased `base/<next_epoch>/...` records BEFORE `Publish`.
    pub pre_publish_record_batches: Vec<Vec<(Vec<u8>, Vec<u8>)>>,
    /// Surviving predicted live overlays to fold into the shadow stage BEFORE `Publish`.
    pub stage_puts: Vec<(String, Vec<u8>)>,
    pub stage_removes: Vec<String>,
    /// Single `O(1)` pointer record committed atomically inside `StageEdit::Publish`.
    pub publish_pointer_record: (Vec<u8>, Vec<u8>),
    /// Displaced old-epoch base record keys to reclaim in follow-up batches after `Publish`.
    pub post_publish_reclaim_keys: Vec<Vec<u8>>,
}

/// Accepted decided write pinned to ONE specific unit while that unit's cut lags
/// `decision_pos` (`LLP 5000.006 §4.1` Layer 1: materialized live, NOT marked `pending`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptedBehindWrite {
    pub op_id: u64,
    pub decision_pos: u64,
    pub unit_key: String,
    pub collection: CollectionId,
    pub key: String,
    pub op: ReplayableOp,
}

/// Logical row envelope separating live payload, Exact3 `local_only` `_sb6_pending`,
/// and trailing nullable `_sb6_extra` unknown higher-numbered LLP 1202 fields
/// (`LLP 5000.006 §1.2`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exact3RowEnvelope {
    pub payload: Vec<u8>,
    pub pending: Option<bool>,
    pub extra_unknown_fields: Option<Vec<u8>>,
}

/// Reference Tier-3 materialized-store CQRS coordinator enforcing Exact3 LLP 1203.004 D2
/// and Snapback 6 LLP 5000.006 §4 (per-unit Layer-1 `AcceptedBehind` + Layer-2 `Undecided`).
pub struct MaterializedCqrsEngine {
    shape: u32,
    version: u32,
    max_batch_bytes: usize,
    next_op_id: u64,
    epoch: BTreeMap<CollectionId, u32>,
    confirmed_live: BTreeMap<(CollectionId, String), Vec<u8>>,
    live_rows: BTreeMap<(CollectionId, String), Vec<u8>>,
    bases: BTreeMap<(CollectionId, String), TaggedBaseRecord>,
    /// Layer 1: accepted decided writes awaiting per-unit catch-up (`!pending`).
    accepted_behind: Vec<AcceptedBehindWrite>,
    /// Layer 2: undecided pending actions (`pending`).
    outbox: Vec<PendingAction>,
}

impl MaterializedCqrsEngine {
    pub fn new(shape: u32, version: u32, max_batch_bytes: usize) -> Self {
        Self {
            shape,
            version,
            max_batch_bytes: max_batch_bytes.max(1024),
            next_op_id: 1,
            epoch: BTreeMap::new(),
            confirmed_live: BTreeMap::new(),
            live_rows: BTreeMap::new(),
            bases: BTreeMap::new(),
            accepted_behind: Vec::new(),
            outbox: Vec::new(),
        }
    }

    pub fn accepted_behind(&self) -> &[AcceptedBehindWrite] {
        &self.accepted_behind
    }

    /// Returns `true` iff `(collection, key)` carries a Layer-2 undecided prediction
    /// (`_sb6_pending = Some(true)`). Returns `false` when ONLY Layer-1 accepted-behind
    /// writes are present (`LLP 5000.006 §5.1` / `LLP 5000.000 P6`).
    pub fn is_pending_marked(&self, collection: CollectionId, key: &str) -> bool {
        self.outbox.iter().any(|p| {
            p.collection == collection && p.key == key && p.mode == PredictionMode::Predicted
        })
    }

    /// Admits a local action that also declares read dependencies (`read_keys`), enforcing
    /// a read+write causal barrier (`LLP 5000.006 §4.2`): if any prior `NoLocalPrediction`
    /// action writes a key in `read_keys` OR `(collection, key)`, this action also queues
    /// as `NoLocalPrediction`. Note: held `behind` units DO evaluate per P6!
    pub fn admit_local_with_reads(
        &mut self,
        collection: CollectionId,
        key: impl Into<String>,
        op: ReplayableOp,
        read_keys: &[(CollectionId, String)],
        hits_unheld_or_staged: bool,
    ) -> (PendingAction, CqrsBatchPlan) {
        let key = key.into();
        let read_hits_demoted = read_keys.iter().any(|(rc, rk)| {
            self.outbox.iter().any(|p| {
                p.collection == *rc && p.key == *rk && p.mode == PredictionMode::NoLocalPrediction
            })
        });
        self.admit_local(collection, key, op, hits_unheld_or_staged || read_hits_demoted)
    }

    /// Promotes an accepted undecided action (`op_id`, decided at `decision_pos`) out of
    /// Layer 2 (`pending`) into per-unit Layer 1 (`AcceptedBehind`, `!pending`) for every
    /// held unit still behind `decision_pos` (`LLP 5000.006 §4.1`).
    pub fn promote_accepted_to_behind_units(
        &mut self,
        op_id: u64,
        decision_pos: u64,
        behind_writes: Vec<(String, CollectionId, String, ReplayableOp)>,
    ) -> CqrsBatchPlan {
        let mut touched_keys = BTreeSet::new();
        self.outbox.retain(|p| {
            if p.op_id == op_id {
                touched_keys.insert((p.collection, p.key.clone()));
                false
            } else {
                true
            }
        });
        for (unit_key, collection, key, op) in behind_writes {
            let ck = (collection, key.clone());
            touched_keys.insert(ck.clone());
            if !self.bases.contains_key(&ck) {
                let confirmed = match self.confirmed_live.get(&ck) {
                    Some(bytes) => ConfirmedBase::Present(bytes.clone()),
                    None => ConfirmedBase::Absent,
                };
                self.bases.insert(
                    ck,
                    TaggedBaseRecord {
                        shape: self.shape,
                        version: self.version,
                        state: confirmed,
                    },
                );
            }
            self.accepted_behind.push(AcceptedBehindWrite {
                op_id,
                decision_pos,
                unit_key,
                collection,
                key,
                op,
            });
        }
        let mut combined = CqrsBatchPlan::default();
        for (col, key) in touched_keys {
            let sub = self.recompute_key_plan(col, &key);
            combined.live_puts.extend(sub.live_puts);
            combined.live_removes.extend(sub.live_removes);
            combined.record_puts.extend(sub.record_puts);
            combined.record_deletes.extend(sub.record_deletes);
        }
        combined
    }

    /// Settles ONE specific unit `unit_key` to `unit_cut` (`LLP 5000.006 §4.1`):
    /// drops ONLY Layer-1 writes belonging to `unit_key` with `decision_pos <= unit_cut`,
    /// preserving Layer-1 writes from the same action targeting any other still-behind unit!
    pub fn settle_unit(
        &mut self,
        unit_key: &str,
        unit_cut: u64,
        confirmed_updates: &[(CollectionId, String, ConfirmedBase)],
    ) -> CqrsBatchPlan {
        let mut touched = BTreeSet::new();
        self.accepted_behind.retain(|w| {
            if w.unit_key == unit_key && w.decision_pos <= unit_cut {
                touched.insert((w.collection, w.key.clone()));
                false
            } else {
                true
            }
        });
        for (col, key, conf) in confirmed_updates {
            let ck = (*col, key.clone());
            touched.insert(ck.clone());
            match conf {
                ConfirmedBase::Present(bytes) => {
                    self.confirmed_live.insert(ck.clone(), bytes.clone());
                }
                ConfirmedBase::Absent | ConfirmedBase::Unheld => {
                    self.confirmed_live.remove(&ck);
                }
            }
            if let Some(existing_base) = self.bases.get_mut(&ck) {
                existing_base.state = conf.clone();
            }
        }
        let mut combined = CqrsBatchPlan::default();
        for (col, key) in touched {
            let sub = self.recompute_key_plan(col, &key);
            combined.live_puts.extend(sub.live_puts);
            combined.live_removes.extend(sub.live_removes);
            combined.record_puts.extend(sub.record_puts);
            combined.record_deletes.extend(sub.record_deletes);
        }
        combined
    }

    pub fn current_epoch(&self, collection: CollectionId) -> u32 {
        self.epoch.get(&collection).copied().unwrap_or(0)
    }

    pub fn live_row(&self, collection: CollectionId, key: &str) -> Option<&[u8]> {
        self.live_rows
            .get(&(collection, key.to_owned()))
            .map(Vec::as_slice)
    }

    pub fn base_record(&self, collection: CollectionId, key: &str) -> Option<&TaggedBaseRecord> {
        self.bases.get(&(collection, key.to_owned()))
    }

    pub fn outbox(&self) -> &[PendingAction] {
        &self.outbox
    }

    fn base_key_for(&self, collection: CollectionId, key: &str) -> Vec<u8> {
        let ep = self.current_epoch(collection);
        if ep == 0 {
            sparse_base_key(collection, key.as_bytes())
        } else {
            epoch_base_key(ep, collection, key.as_bytes())
        }
    }

    /// Admits a local user action. Enforces:
    /// 1. Per-key causal barrier: if any `NoLocalPrediction` op is already queued for `(C, K)`,
    ///    the new op MUST also queue as `NoLocalPrediction`.
    /// 2. `max_batch_bytes` admission check: if `live + first-touch base + outbox` exceeds the
    ///    budget (or `force_no_prediction` is true, e.g. rule read hit an unheld span), falls
    ///    back cleanly to `NoLocalPrediction` with zero live mutation.
    pub fn admit_local(
        &mut self,
        collection: CollectionId,
        key: impl Into<String>,
        op: ReplayableOp,
        force_no_prediction: bool,
    ) -> (PendingAction, CqrsBatchPlan) {
        let key = key.into();
        let op_id = self.next_op_id;
        self.next_op_id += 1;

        let has_barrier = self.outbox.iter().any(|p| {
            p.collection == collection && p.key == key && p.mode == PredictionMode::NoLocalPrediction
        });

        let ck = (collection, key.clone());
        let first_touch = !self.bases.contains_key(&ck);
        let existing_live = self.live_rows.get(&ck).map(Vec::as_slice);
        let predicted_next = op.apply(existing_live);
        let base_cost = if first_touch {
            let base_bytes = existing_live.map_or(16, |b| 16 + b.len());
            47 + base_bytes
        } else {
            0
        };
        let live_cost = predicted_next.as_ref().map_or(64, |b| 64 + b.len());
        let total_cost = base_cost + live_cost + op.approx_bytes();

        let mode = if force_no_prediction || has_barrier || total_cost > self.max_batch_bytes {
            PredictionMode::NoLocalPrediction
        } else {
            PredictionMode::Predicted
        };

        let action = PendingAction {
            op_id,
            collection,
            key: key.clone(),
            op,
            mode,
        };
        self.outbox.push(action.clone());

        let mut plan = CqrsBatchPlan::default();
        if mode == PredictionMode::Predicted {
            if first_touch {
                let confirmed = match self.confirmed_live.get(&ck) {
                    Some(bytes) => ConfirmedBase::Present(bytes.clone()),
                    None => ConfirmedBase::Absent,
                };
                let rec = TaggedBaseRecord {
                    shape: self.shape,
                    version: self.version,
                    state: confirmed,
                };
                plan.record_puts
                    .push((self.base_key_for(collection, &key), rec.encode()));
                self.bases.insert(ck.clone(), rec);
            }
            match predicted_next {
                Some(bytes) => {
                    self.live_rows.insert(ck, bytes.clone());
                    plan.live_puts.push((collection, key, bytes));
                }
                None => {
                    self.live_rows.remove(&ck);
                    plan.live_removes.push((collection, key));
                }
            }
        }
        (action, plan)
    }

    /// Reconciles one key after either:
    /// - a server confirmation carrying `applied_through_op_id` watermark and new confirmed state
    /// - a server refusal of `refused_op_id` (leaving all other pending ops intact!)
    ///
    /// Replays ALL surviving `Predicted` ops on `(C, K)` in outbox order over `base(C, K)` and
    /// deletes `base(C, K)` iff zero `Predicted` ops remain. If a larger confirmed server image
    /// would overflow `max_batch_bytes` when paired with a predicted overlay, demotes surviving
    /// predictions for `(C, K)` to `NoLocalPrediction` and deletes `base(C, K)` atomically.
    pub fn settle_key(
        &mut self,
        collection: CollectionId,
        key: &str,
        applied_through_op_id: Option<u64>,
        refused_op_id: Option<u64>,
        new_confirmed: Option<ConfirmedBase>,
    ) -> CqrsBatchPlan {
        let ck = (collection, key.to_owned());

        // 1. Drop covered (watermark) and refused ops from outbox.
        self.outbox.retain(|p| {
            if p.collection != collection || p.key != key {
                return true;
            }
            if applied_through_op_id.is_some_and(|wm| p.op_id <= wm) {
                return false;
            }
            if refused_op_id.is_some_and(|refused| p.op_id == refused) {
                return false;
            }
            true
        });

        // 2. Advance confirmed state if server delivered one.
        if let Some(conf) = new_confirmed {
            match &conf {
                ConfirmedBase::Present(bytes) => {
                    self.confirmed_live.insert(ck.clone(), bytes.clone());
                }
                ConfirmedBase::Absent | ConfirmedBase::Unheld => {
                    self.confirmed_live.remove(&ck);
                }
            }
            if let Some(existing_base) = self.bases.get_mut(&ck) {
                existing_base.state = conf;
            }
        }

        self.recompute_key_plan(collection, key)
    }

    /// Builds post-`Replace(Page)` unconditional sibling deltas (LLP 1203.004 D2):
    /// updates `base(C, K)` from confirmed page rows for every key in `[lo_inclusive, hi_inclusive]`
    /// and emits explicit `live_puts`/`live_removes` to append AFTER `DeltaEdit::Replace(page)` in
    /// the same batch so live rows with `stamp > captured_seq` are unconditionally reconciled!
    pub fn reconcile_after_page_replace(
        &mut self,
        collection: CollectionId,
        confirmed_page_rows: &BTreeMap<String, Vec<u8>>,
        covered_keys: &BTreeSet<String>,
        applied_through_op_id: Option<u64>,
    ) -> CqrsBatchPlan {
        let mut affected: BTreeSet<String> = covered_keys.clone();
        for p in &self.outbox {
            if p.collection == collection {
                affected.insert(p.key.clone());
            }
        }
        let mut combined = CqrsBatchPlan::default();
        for key in affected {
            let new_conf = if let Some(bytes) = confirmed_page_rows.get(&key) {
                Some(ConfirmedBase::Present(bytes.clone()))
            } else if covered_keys.contains(&key) {
                Some(ConfirmedBase::Absent)
            } else {
                None
            };
            let sub = self.settle_key(collection, &key, applied_through_op_id, None, new_conf);
            combined.live_puts.extend(sub.live_puts);
            combined.live_removes.extend(sub.live_removes);
            combined.record_puts.extend(sub.record_puts);
            combined.record_deletes.extend(sub.record_deletes);
        }
        combined
    }

    /// Plans a `StageEdit::Publish` reconciliation using an `O(1)` base-epoch pointer swap
    /// (preventing aggregate `base` record rewrites from ever overflowing `MAX_BATCH_BYTES` in
    /// the `Publish` batch!).
    pub fn plan_staged_publish(
        &mut self,
        collection: CollectionId,
        staged_confirmed: &BTreeMap<String, Vec<u8>>,
        applied_through_op_id: Option<u64>,
    ) -> StagedPublishPlan {
        // Apply watermark for this collection.
        if let Some(wm) = applied_through_op_id {
            self.outbox
                .retain(|p| !(p.collection == collection && p.op_id <= wm));
        }

        // Replace confirmed state for this collection with the staged confirmed snapshot.
        self.confirmed_live.retain(|(c, _), _| *c != collection);
        for (k, v) in staged_confirmed {
            self.confirmed_live
                .insert((collection, k.clone()), v.clone());
        }

        let old_epoch = self.current_epoch(collection);
        let next_epoch = old_epoch.checked_add(1).expect("base epoch overflow");

        let mut old_keys_to_reclaim = Vec::new();
        for (c, k) in self.bases.keys() {
            if *c == collection {
                old_keys_to_reclaim.push(if old_epoch == 0 {
                    sparse_base_key(collection, k.as_bytes())
                } else {
                    epoch_base_key(old_epoch, collection, k.as_bytes())
                });
            }
        }
        self.bases.retain(|(c, _), _| *c != collection);

        // Rebuild live rows & new epoch bases strictly from staged_confirmed + surviving Predicted ops.
        self.live_rows.retain(|(c, _), _| *c != collection);
        for (k, v) in staged_confirmed {
            self.live_rows.insert((collection, k.clone()), v.clone());
        }

        let pending_keys: BTreeSet<String> = self
            .outbox
            .iter()
            .filter(|p| p.collection == collection && p.mode == PredictionMode::Predicted)
            .map(|p| p.key.clone())
            .collect();

        let mut pre_batches: Vec<Vec<(Vec<u8>, Vec<u8>)>> = Vec::new();
        let mut cur_batch: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut cur_bytes = 0usize;
        let mut stage_puts = Vec::new();
        let mut stage_removes = Vec::new();

        for key in pending_keys {
            let conf = match staged_confirmed.get(&key) {
                Some(b) => ConfirmedBase::Present(b.clone()),
                None => ConfirmedBase::Absent,
            };
            let rec = TaggedBaseRecord {
                shape: self.shape,
                version: self.version,
                state: conf,
            };
            let encoded = rec.encode();
            let rec_key = epoch_base_key(next_epoch, collection, key.as_bytes());
            let entry_bytes = rec_key.len() + encoded.len() + 32;
            if !cur_batch.is_empty() && cur_bytes + entry_bytes > self.max_batch_bytes {
                pre_batches.push(std::mem::take(&mut cur_batch));
                cur_bytes = 0;
            }
            cur_bytes += entry_bytes;
            cur_batch.push((rec_key, encoded));
            self.bases.insert((collection, key.clone()), rec);

            // Replay surviving Predicted ops into the shadow stage!
            let effective = self.replay_predicted(collection, &key);
            match effective {
                Some(bytes) => {
                    self.live_rows.insert((collection, key.clone()), bytes.clone());
                    stage_puts.push((key, bytes));
                }
                None => {
                    self.live_rows.remove(&(collection, key.clone()));
                    stage_removes.push(key);
                }
            }
        }
        if !cur_batch.is_empty() {
            pre_batches.push(cur_batch);
        }

        self.epoch.insert(collection, next_epoch);
        StagedPublishPlan {
            next_epoch,
            pre_publish_record_batches: pre_batches,
            stage_puts,
            stage_removes,
            publish_pointer_record: (
                base_epoch_pointer_key(collection),
                next_epoch.to_be_bytes().to_vec(),
            ),
            post_publish_reclaim_keys: old_keys_to_reclaim,
        }
    }

    /// Transitions pending keys covered by `Mark(Hole)` to `ConfirmedBase::Unheld`, chunking
    /// record updates so each light `Mark(Hole)` batch stays strictly `<= MAX_HOLE_BATCH_BYTES`
    /// (4,096 B).
    pub fn plan_mark_hole_chunks(
        &mut self,
        collection: CollectionId,
        evicted_keys: &[String],
    ) -> Vec<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut chunks: Vec<Vec<(Vec<u8>, Vec<u8>)>> = Vec::new();
        let mut cur = Vec::new();
        let mut cur_bytes = 256usize; // reserve overhead for Mark(Hole) delta + header
        for key in evicted_keys {
            let ck = (collection, key.clone());
            self.confirmed_live.remove(&ck);
            if let Some(base) = self.bases.get_mut(&ck) {
                base.state = ConfirmedBase::Unheld;
                let rec_val = base.encode();
                let rec_key = self.base_key_for(collection, key);
                let cost = rec_key.len() + rec_val.len() + 16;
                if !cur.is_empty() && cur_bytes + cost > MAX_HOLE_BATCH_BYTES {
                    chunks.push(std::mem::take(&mut cur));
                    cur_bytes = 256;
                }
                cur_bytes += cost;
                cur.push((rec_key, rec_val));
            } else {
                self.live_rows.remove(&ck);
            }
        }
        if !cur.is_empty() {
            chunks.push(cur);
        }
        chunks
    }

    /// Verifies the exact two-layer D2/LLP 5000.006 CQRS invariant across EVERY key in memory!
    pub fn assert_invariant(&self) {
        let mut overlaid_keys = BTreeSet::new();
        for w in &self.accepted_behind {
            overlaid_keys.insert((w.collection, w.key.clone()));
        }
        for p in &self.outbox {
            if p.mode == PredictionMode::Predicted {
                overlaid_keys.insert((p.collection, p.key.clone()));
            }
        }
        // 1. Base record set MUST equal overlaid_keys (Layer 1 U Layer 2) exactly!
        let base_keys: BTreeSet<(CollectionId, String)> = self.bases.keys().cloned().collect();
        assert_eq!(base_keys, overlaid_keys, "base record set drifted from overlaid keys");

        // 2. Every live key matches confirmed (if unoverlaid) or replay(base, Layer 1 ++ Layer 2).
        let mut all_keys: BTreeSet<(CollectionId, String)> = BTreeSet::new();
        all_keys.extend(self.confirmed_live.keys().cloned());
        all_keys.extend(self.live_rows.keys().cloned());
        all_keys.extend(overlaid_keys.iter().cloned());
        for (col, key) in all_keys {
            let expected = if overlaid_keys.contains(&(col, key.clone())) {
                self.replay_predicted(col, &key)
            } else {
                self.confirmed_live.get(&(col, key.clone())).cloned()
            };
            assert_eq!(
                self.live_rows.get(&(col, key.clone())),
                expected.as_ref(),
                "CQRS invariant violated for ({col}, {key})"
            );
        }
    }

    fn replay_predicted(&self, collection: CollectionId, key: &str) -> Option<Vec<u8>> {
        let ck = (collection, key.to_owned());
        let mut current = match self.bases.get(&ck).map(|b| &b.state) {
            Some(ConfirmedBase::Present(bytes)) => Some(bytes.clone()),
            Some(ConfirmedBase::Absent) | Some(ConfirmedBase::Unheld) | None => None,
        };
        // Layer 1: accepted decided writes for behind units (in decision/op order).
        for w in &self.accepted_behind {
            if w.collection == collection && w.key == key {
                current = w.op.apply(current.as_deref());
            }
        }
        // Layer 2: undecided predicted ops (in outbox order).
        for p in &self.outbox {
            if p.collection == collection && p.key == key && p.mode == PredictionMode::Predicted {
                current = p.op.apply(current.as_deref());
            }
        }
        current
    }

    fn recompute_key_plan(&mut self, collection: CollectionId, key: &str) -> CqrsBatchPlan {
        let ck = (collection, key.to_owned());
        let mut plan = CqrsBatchPlan::default();
        let has_layer1 = self
            .accepted_behind
            .iter()
            .any(|w| w.collection == collection && w.key == key);
        let has_layer2 = self
            .outbox
            .iter()
            .any(|p| p.collection == collection && p.key == key && p.mode == PredictionMode::Predicted);

        if !has_layer1 && !has_layer2 {
            if self.bases.remove(&ck).is_some() {
                plan.record_deletes.push(self.base_key_for(collection, key));
            }
            match self.confirmed_live.get(&ck).cloned() {
                Some(bytes) => {
                    self.live_rows.insert(ck, bytes.clone());
                    plan.live_puts.push((collection, key.to_owned(), bytes));
                }
                None => {
                    self.live_rows.remove(&ck);
                    plan.live_removes.push((collection, key.to_owned()));
                }
            }
            return plan;
        }

        // Check if confirmed base + replayed live exceeds max_batch_bytes; if so, demote surviving
        // predictions for this key to NoLocalPrediction and clear base atomically!
        let replayed = self.replay_predicted(collection, key);
        let base_encoded = self.bases.get(&ck).map(TaggedBaseRecord::encode).unwrap_or_default();
        let combined_bytes = 64 + base_encoded.len() + replayed.as_ref().map_or(0, Vec::len);
        if combined_bytes > self.max_batch_bytes {
            for p in &mut self.outbox {
                if p.collection == collection && p.key == key {
                    p.mode = PredictionMode::NoLocalPrediction;
                }
            }
            if self.bases.remove(&ck).is_some() {
                plan.record_deletes.push(self.base_key_for(collection, key));
            }
            match self.confirmed_live.get(&ck).cloned() {
                Some(bytes) => {
                    self.live_rows.insert(ck, bytes.clone());
                    plan.live_puts.push((collection, key.to_owned(), bytes));
                }
                None => {
                    self.live_rows.remove(&ck);
                    plan.live_removes.push((collection, key.to_owned()));
                }
            }
            return plan;
        }

        if let Some(base) = self.bases.get(&ck) {
            plan.record_puts
                .push((self.base_key_for(collection, key), base.encode()));
        }
        match replayed {
            Some(bytes) => {
                self.live_rows.insert(ck, bytes.clone());
                plan.live_puts.push((collection, key.to_owned(), bytes));
            }
            None => {
                self.live_rows.remove(&ck);
                plan.live_removes.push((collection, key.to_owned()));
            }
        }
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_action_refusal_watermark_replay_causal_barrier_and_staged_epoch_swap_hold() {
        let mut eng = MaterializedCqrsEngine::new(1, 1, 2048);

        // Seed confirmed counter = 10 on key "score".
        eng.settle_key(
            1,
            "score",
            None,
            None,
            Some(ConfirmedBase::Present(10_i64.to_le_bytes().to_vec())),
        );
        eng.assert_invariant();

        // 1. Two stacked optimistic counter edits (+5 -> 15, +3 -> 18).
        let (a1, p1) = eng.admit_local(1, "score", ReplayableOp::AddCounter(5), false);
        assert_eq!(a1.mode, PredictionMode::Predicted);
        assert_eq!(p1.record_puts.len(), 1);
        assert_eq!(p1.record_puts[0].0.len(), 42);
        let (a2, p2) = eng.admit_local(1, "score", ReplayableOp::AddCounter(3), false);
        assert_eq!(a2.mode, PredictionMode::Predicted);
        // Second touch MUST NOT overwrite base!
        assert!(p2.record_puts.is_empty());
        assert_eq!(
            eng.live_row(1, "score"),
            Some(&18_i64.to_le_bytes()[..])
        );
        eng.assert_invariant();

        // 2. Refusing a1 MUST replay a2 (+3) over confirmed base (10) -> 13 (NOT wipe a2 to 10!).
        let _ = eng.settle_key(1, "score", None, Some(a1.op_id), None);
        assert_eq!(
            eng.live_row(1, "score"),
            Some(&13_i64.to_le_bytes()[..])
        );
        assert!(eng.base_record(1, "score").is_some());
        eng.assert_invariant();

        // 3. Server confirms with watermark applied_through_op_id = a2.op_id and confirmed = 13:
        //    MUST drop a2 before replay (never double-count to 16!) and delete base!
        let settle_p = eng.settle_key(
            1,
            "score",
            Some(a2.op_id),
            None,
            Some(ConfirmedBase::Present(13_i64.to_le_bytes().to_vec())),
        );
        assert_eq!(settle_p.record_deletes.len(), 1);
        assert_eq!(
            eng.live_row(1, "score"),
            Some(&13_i64.to_le_bytes()[..])
        );
        assert!(eng.base_record(1, "score").is_none());
        eng.assert_invariant();

        // 4. Oversize action falls back to NoLocalPrediction AND erects per-key causal barrier!
        let (big, big_p) = eng.admit_local(1, "k_big", ReplayableOp::Put(vec![b'X'; 1800]), false);
        assert_eq!(big.mode, PredictionMode::NoLocalPrediction);
        assert!(big_p.live_puts.is_empty());
        assert!(big_p.record_puts.is_empty());
        let (after_big, after_p) = eng.admit_local(1, "k_big", ReplayableOp::Put(b"tiny".to_vec()), false);
        assert_eq!(after_big.mode, PredictionMode::NoLocalPrediction);
        assert!(after_p.live_puts.is_empty());
        eng.assert_invariant();

        // 5. StageEdit::Publish with O(1) base-epoch pointer swap over multiple pending keys!
        let (k1, _) = eng.admit_local(1, "row1", ReplayableOp::Put(vec![1; 600]), false);
        let (k2, _) = eng.admit_local(1, "row2", ReplayableOp::Put(vec![2; 600]), false);
        assert_eq!(k1.mode, PredictionMode::Predicted);
        assert_eq!(k2.mode, PredictionMode::Predicted);
        let staged_conf = BTreeMap::from([("row1".to_owned(), vec![9; 600])]);
        let pub_plan = eng.plan_staged_publish(1, &staged_conf, None);
        assert_eq!(pub_plan.next_epoch, 1);
        assert_eq!(pub_plan.publish_pointer_record.0.len(), 15);
        assert_eq!(pub_plan.stage_puts.len(), 2);
        assert!(!pub_plan.pre_publish_record_batches.is_empty());
        eng.assert_invariant();

        // 6. Mark(Hole) transitions pending key base to Unheld -> refusal deletes instead of resurrecting!
        let chunks = eng.plan_mark_hole_chunks(1, &["row1".to_owned()]);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            eng.base_record(1, "row1").unwrap().state,
            ConfirmedBase::Unheld
        );
        let _ = eng.settle_key(1, "row1", None, Some(k1.op_id), None);
        assert_eq!(eng.live_row(1, "row1"), None);
        eng.assert_invariant();
    }

    #[test]
    fn per_unit_layer1_keeps_behind_message_visible_after_account_roots_settles() {
        let mut eng = MaterializedCqrsEngine::new(1, 1, 4096);
        let roots_col = 10u32;
        let msgs_col = 11u32;

        // Undecided chat send writes message key "m1" (marked pending = true).
        let (send_act, _) = eng.admit_local(msgs_col, "m1", ReplayableOp::Put(b"hi".to_vec()), false);
        assert!(eng.is_pending_marked(msgs_col, "m1"));

        // Server accepts send at decision_pos = 50 touching BOTH AccountRoots ("roots") and behind segment ("seg:c1:0").
        eng.promote_accepted_to_behind_units(
            send_act.op_id,
            50,
            vec![
                ("roots".into(), roots_col, "c1".into(), ReplayableOp::Put(b"latest=50".to_vec())),
                ("seg:c1:0".into(), msgs_col, "m1".into(), ReplayableOp::Put(b"hi".to_vec())),
            ],
        );
        // P6: accepted-but-behind is NOT marked pending, yet stays materialized live!
        assert!(!eng.is_pending_marked(msgs_col, "m1"));
        assert_eq!(eng.live_row(msgs_col, "m1"), Some(b"hi".as_slice()));
        assert_eq!(eng.live_row(roots_col, "c1"), Some(b"latest=50".as_slice()));
        eng.assert_invariant();

        // Settling AccountRoots ("roots") to cut 50 MUST clear ONLY "roots", keeping "seg:c1:0" message "m1" alive!
        let _ = eng.settle_unit(
            "roots",
            50,
            &[(roots_col, "c1".into(), ConfirmedBase::Present(b"latest=50".to_vec()))],
        );
        assert!(eng.base_record(roots_col, "c1").is_none());
        assert!(eng.base_record(msgs_col, "m1").is_some());
        assert_eq!(eng.live_row(msgs_col, "m1"), Some(b"hi".as_slice()));
        eng.assert_invariant();

        // Now settling "seg:c1:0" to cut 50 cleans up the base record with zero double-replay!
        let settle_seg = eng.settle_unit(
            "seg:c1:0",
            50,
            &[(msgs_col, "m1".into(), ConfirmedBase::Present(b"hi".to_vec()))],
        );
        assert_eq!(settle_seg.record_deletes.len(), 1);
        assert!(eng.base_record(msgs_col, "m1").is_none());
        assert_eq!(eng.live_row(msgs_col, "m1"), Some(b"hi".as_slice()));
        eng.assert_invariant();

        // Read+write causal barrier: if an oversize action writing "k_w" is demoted, a later action
        // READING "k_w" and writing a DIFFERENT key "k_other" MUST also queue NoLocalPrediction!
        let (big, _) = eng.admit_local(msgs_col, "k_w", ReplayableOp::Put(vec![7u8; 5000]), false);
        assert_eq!(big.mode, PredictionMode::NoLocalPrediction);
        let (dep, _) = eng.admit_local_with_reads(
            msgs_col,
            "k_other",
            ReplayableOp::Put(b"small".to_vec()),
            &[(msgs_col, "k_w".into())],
            false,
        );
        assert_eq!(dep.mode, PredictionMode::NoLocalPrediction);
        eng.assert_invariant();
    }
}
