//! Sans-I/O Tier-3 multi-partition sync driver (`Tier3SyncDriver<P: Port>`)
//! implementing `LLP 5000.006` (The Device Half):
//!
//! - Per-unit cuts (`Held` / `Behind` / `NotAttached`) + disjoint `AccountRoots`,
//! - Per-unit dual-pin decided-record retention (`D` durability pin + per-unit cut pin),
//! - Distinct `DurabilityBackpressure` (suppressed in honest `Ephemeral` mode) vs.
//!   `UnitCatchupBackpressure`, plus `act()`-only kept-refusal cap,
//! - Stateless client-owned `(collection, row_key)` `TransferCursor`s with atomic staging
//!   and invisible-until-publish semantics (`P15`),
//! - Server-stored `attached_version` + `attached_digest` zero-bloat polls with automatic
//!   `AttachedResyncRequired` recovery (`LLP 5000.007 D1.2`),
//! - Non-destructive read-time `expires_at` enforcement (`LLP 5000.006 §3.2`),
//! - Chain-equality `WrongIncarnation` restore reconciliation with durable
//!   `sb6/changed_verdicts/` records (`LLP 5000.006 §5.5`), and
//! - `FAMILY_RETIRED` conversion of undecided ops into kept refusals (`LLP 5000.006 §5.3`).
//!
//! Zero SQLite, zero `tokio`, `#![forbid(unsafe_code)]`.

// @ref LLP 5000.006#1-exact3-storecollection-layout--real-portv1_preview-binding — sans-I/O multi-partition driver over narrow Port trait
// @ref LLP 5000.006#4-per-unit-layer-1-cqrs-overlay-p6-behind-unit-evaluation--dual-pin-retention — dual-pin retention + honest Ephemeral mode
// @ref LLP 5000.006#5-settled-resolutions-of-llp-5000000-7 — chain-equality restore reconciliation + durable changed_verdicts
// @ref LLP 5000.008#summary — device CQRS Layer-1 resolved_writes + Layer-2 collection-scoped NotHeld barrier (D5)
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use snapback6_wire::row::{Operation, Row};
use snapback6_wire::rules::{
    CallerPolicy, ClosedFormOp, OpEvalContext, OpEvalOutcome, OpInstr, OpRole, OpSlotLookup,
    OpSnapshot, eval_closed_form,
};
use snapback6_wire::tier3_wire::{
    DurabilityModeFlag, PartitionId, ResolvedRowWrite, Role, StagedPage, Tier3Action, Tier3Outcome,
    Tier3Refusal, Tier3SubmittedAction, Tier3SyncReply, Tier3SyncRequest, TransferCursor, UnitId,
    attached_units_digest,
};
use snapback6_wire::{Chain, Digest32, Installation, Salt, genesis_chain, next_chain, reason};

use crate::TerminalState;
use crate::port::{Batch, DriverRecordWrite, Port, PortError, PublishedUnitRows, Snapshot};

type PhaseADetachSpec = (String, Option<(String, String)>, Vec<DriverRecordWrite>);

const REC_T3_HEAD: &str = "sb6/t3/head";
const REC_T3_UNIT_CUT_PREFIX: &str = "sb6/t3/unit_cut/";
const REC_T3_READERSHIP_PREFIX: &str = "sb6/t3/readership/";
const REC_T3_TRANSFER_PREFIX: &str = "sb6/t3/transfer/";
const REC_T3_STAGED_PREFIX: &str = "sb6/t3/staged/";
const REC_T3_UNDECIDED_PREFIX: &str = "sb6/t3/undecided/";
const REC_T3_DECIDED_PREFIX: &str = "sb6/t3/decided/";
const REC_T3_CHAIN_PREFIX: &str = "sb6/t3/chain/";
const REC_T3_REFUSAL_PREFIX: &str = "sb6/t3/refusal/";
const REC_T3_CHANGED_VERDICT_PREFIX: &str = "sb6/changed_verdicts/";
const REC_T3_WANT_ATTACH: &str = "sb6/t3/want_attach";
const REC_T3_WANT_RELEASE: &str = "sb6/t3/want_release";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitCoverage {
    Held,
    Behind,
    NotAttached,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tier3UnitView {
    pub coverage: UnitCoverage,
    pub cut: Option<u64>,
    pub rows: BTreeMap<(String, String), Vec<u8>>,
    pub pending_keys: BTreeSet<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3DriverLimits {
    pub max_pending: usize,
    pub max_decided_durability: usize,
    pub max_cut_lag: usize,
    pub max_kept_refusals: usize,
    pub max_reply_bytes: u32,
    pub page_rows_limit: u32,
}

impl Default for Tier3DriverLimits {
    fn default() -> Self {
        Self {
            max_pending: 512,
            max_decided_durability: 1024,
            max_cut_lag: 256,
            max_kept_refusals: 128,
            max_reply_bytes: 1_048_576,
            page_rows_limit: 64,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3DriverHead {
    pub incarnation: u64,
    pub installation: Installation,
    pub account_id: String,
    pub schema_family: u32,
    pub schema_revision: u32,
    pub cut: u64,
    pub durable_position: u64,
    pub durability_mode: DurabilityModeFlag,
    pub frontier: u64,
    pub last_saved: u64,
    pub frontier_chain: Chain,
    pub last_chain: Chain,
    pub attached_version: u64,
    pub attached_digest: Digest32,
    pub need_resync_attached: bool,
    pub terminal: Option<TerminalState>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadershipMeta {
    pub partition: PartitionId,
    #[serde(default)]
    pub parent_partition: Option<PartitionId>,
    pub role: Option<Role>,
    pub expires_at: Option<i64>,
    pub order_key: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3PendingRecord {
    pub number: u64,
    pub salt: Salt,
    pub action: Tier3Action,
    pub chain: Chain,
    /// Set when replaying a previously decided post-`D` action after server restore so a
    /// flipped verdict emits a durable `sb6/changed_verdicts/` report (`LLP 5000.006 §5.5`).
    pub prior_told_accepted: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3DecidedRecord {
    pub number: u64,
    pub salt: Salt,
    pub action: Tier3Action,
    pub outcome: Tier3Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3KeptRefusal {
    pub number: u64,
    pub reason: u8,
    #[serde(default)]
    pub app_reason: u16,
    pub action: Tier3Action,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3ChangedVerdict {
    pub number: u64,
    pub prior_accepted: bool,
    pub new_accepted: bool,
    pub action: Tier3Action,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StagedUnitBuffer {
    unit: UnitId,
    target_cut: u64,
    rows: Vec<(String, String, Vec<u8>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tier3DriverError {
    Port(PortError),
    BacklogFull,
    DurabilityBackpressure,
    UnitCatchupBackpressure,
    KeptRefusalsCapExceeded,
    Terminal(TerminalState),
    NeedsFreshInstallation(&'static str),
    InvalidReply(&'static str),
}

impl From<PortError> for Tier3DriverError {
    fn from(e: PortError) -> Self {
        Self::Port(e)
    }
}

impl std::fmt::Display for Tier3DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Tier3DriverError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tier3InstallOutcome {
    Applied {
        cut: u64,
        durable_position: u64,
        published_units: Vec<UnitId>,
        detached_partitions: Vec<PartitionId>,
        deferred_units: Vec<UnitId>,
        changed_verdicts: usize,
    },
    ResyncAttachedRequired,
    ServerRestored {
        new_incarnation: u64,
        preserved_frontier: u64,
        requeued_post_d: usize,
    },
    CopiedStoreForked {
        new_installation: Installation,
        requeued_actions: usize,
    },
    ServerBackpressure,
    Terminal(TerminalState),
}

/// Sans-I/O Tier-3 multi-partition sync driver over any narrow [`Port`].
pub struct Tier3SyncDriver<P: Port> {
    port: P,
    limits: Tier3DriverLimits,
    head: Tier3DriverHead,
    /// Declared `ClosedForm` operation table (`LLP 5000.008`) for local optimistic CQRS prediction.
    closed_form_ops: BTreeMap<u32, ClosedFormOp>,
}

impl<P: Port> Tier3SyncDriver<P> {
    pub fn open_or_init(
        mut port: P,
        limits: Tier3DriverLimits,
        incarnation: u64,
        installation: Installation,
        account_id: impl Into<String>,
        schema_family: u32,
        schema_revision: u32,
    ) -> Result<Self, Tier3DriverError> {
        let existing = port.snapshot()?.get_driver_record(REC_T3_HEAD)?;
        let head = match existing {
            Some(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| PortError::Corrupt(e.to_string()))?
            }
            None => {
                let acct = account_id.into();
                let genesis = genesis_chain(&installation, incarnation);
                let initial_unit = UnitId::PartitionEager(PartitionId::Account(acct.clone()));
                let init_units = vec![initial_unit.clone()];
                let digest = attached_units_digest(&init_units);
                let head = Tier3DriverHead {
                    incarnation,
                    installation,
                    account_id: acct,
                    schema_family,
                    schema_revision,
                    cut: 0,
                    durable_position: 0,
                    durability_mode: DurabilityModeFlag::AsyncArchive,
                    frontier: 0,
                    last_saved: 0,
                    frontier_chain: genesis,
                    last_chain: genesis,
                    attached_version: 0,
                    attached_digest: digest,
                    need_resync_attached: true,
                    terminal: None,
                };
                let mut records = vec![
                    (
                        REC_T3_HEAD.into(),
                        Some(serde_json::to_vec(&head).unwrap()),
                    ),
                    (
                        unit_cut_key(&initial_unit),
                        Some(serde_json::to_vec(&(initial_unit, 0u64)).unwrap()),
                    ),
                    (
                        format!("{REC_T3_CHAIN_PREFIX}{:020}", 0u64),
                        Some(genesis.to_vec()),
                    ),
                ];
                records.push((REC_T3_WANT_ATTACH.into(), Some(b"[]".to_vec())));
                records.push((REC_T3_WANT_RELEASE.into(), Some(b"[]".to_vec())));
                port.commit(Batch {
                    driver_records: records,
                    ..Default::default()
                })?;
                head
            }
        };
        Ok(Self {
            port,
            limits,
            head,
            closed_form_ops: BTreeMap::new(),
        })
    }

    /// Install the active release's `ClosedForm` operation table for local CQRS prediction
    /// (`LLP 5000.008 D5`).
    pub fn set_closed_form_ops(&mut self, ops: BTreeMap<u32, ClosedFormOp>) {
        self.closed_form_ops = ops;
    }

    pub fn closed_form_ops(&self) -> &BTreeMap<u32, ClosedFormOp> {
        &self.closed_form_ops
    }

    pub fn head(&self) -> &Tier3DriverHead {
        &self.head
    }

    pub fn port(&self) -> &P {
        &self.port
    }

    pub fn into_port(self) -> P {
        self.port
    }

    pub fn pending_actions(&self) -> Result<Vec<Tier3PendingRecord>, Tier3DriverError> {
        let map = self
            .port
            .snapshot()?
            .list_driver_records(REC_T3_UNDECIDED_PREFIX)?;
        let mut out: Vec<Tier3PendingRecord> = Vec::with_capacity(map.len());
        for bytes in map.values() {
            out.push(
                serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?,
            );
        }
        out.sort_by_key(|r| r.number);
        Ok(out)
    }

    pub fn decided_actions(&self) -> Result<Vec<Tier3DecidedRecord>, Tier3DriverError> {
        let map = self
            .port
            .snapshot()?
            .list_driver_records(REC_T3_DECIDED_PREFIX)?;
        let mut out: Vec<Tier3DecidedRecord> = Vec::with_capacity(map.len());
        for bytes in map.values() {
            out.push(
                serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?,
            );
        }
        out.sort_by_key(|r| r.number);
        Ok(out)
    }

    pub fn kept_refusals(&self) -> Result<Vec<Tier3KeptRefusal>, Tier3DriverError> {
        let map = self
            .port
            .snapshot()?
            .list_driver_records(REC_T3_REFUSAL_PREFIX)?;
        let mut out: Vec<Tier3KeptRefusal> = Vec::with_capacity(map.len());
        for bytes in map.values() {
            out.push(
                serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?,
            );
        }
        out.sort_by_key(|r| r.number);
        Ok(out)
    }

    pub fn dismiss_refusal(&mut self, number: u64) -> Result<(), Tier3DriverError> {
        self.port.commit(Batch {
            driver_records: vec![(format!("{REC_T3_REFUSAL_PREFIX}{number:020}"), None)],
            ..Default::default()
        })?;
        Ok(())
    }

    pub fn changed_verdicts(&self) -> Result<Vec<Tier3ChangedVerdict>, Tier3DriverError> {
        let map = self
            .port
            .snapshot()?
            .list_driver_records(REC_T3_CHANGED_VERDICT_PREFIX)?;
        let mut out: Vec<Tier3ChangedVerdict> = Vec::with_capacity(map.len());
        for bytes in map.values() {
            out.push(
                serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?,
            );
        }
        out.sort_by_key(|r| r.number);
        Ok(out)
    }

    pub fn held_units(&self) -> Result<BTreeMap<UnitId, u64>, Tier3DriverError> {
        let map = self
            .port
            .snapshot()?
            .list_driver_records(REC_T3_UNIT_CUT_PREFIX)?;
        let mut out = BTreeMap::new();
        for bytes in map.values() {
            let (u, cut): (UnitId, u64) =
                serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?;
            out.insert(u, cut);
        }
        Ok(out)
    }

    pub fn readership(&self) -> Result<BTreeMap<PartitionId, ReadershipMeta>, Tier3DriverError> {
        let map = self
            .port
            .snapshot()?
            .list_driver_records(REC_T3_READERSHIP_PREFIX)?;
        let mut out = BTreeMap::new();
        for bytes in map.values() {
            let meta: ReadershipMeta =
                serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?;
            out.insert(meta.partition.clone(), meta);
        }
        Ok(out)
    }

    /// Enqueue a unit to attach via bounded stateless keyset transfer (`LLP 5000.006 §2.2`).
    pub fn attach_unit(&mut self, unit: UnitId) -> Result<(), Tier3DriverError> {
        let snap = self.port.snapshot()?;
        let mut want_attach: BTreeSet<UnitId> = read_json_set(&snap, REC_T3_WANT_ATTACH)?;
        let mut want_release: BTreeSet<UnitId> = read_json_set(&snap, REC_T3_WANT_RELEASE)?;
        drop(snap);
        want_release.remove(&unit);
        want_attach.insert(unit);
        self.port.commit(Batch {
            driver_records: vec![
                (
                    REC_T3_WANT_ATTACH.into(),
                    Some(serde_json::to_vec(&want_attach).unwrap()),
                ),
                (
                    REC_T3_WANT_RELEASE.into(),
                    Some(serde_json::to_vec(&want_release).unwrap()),
                ),
            ],
            ..Default::default()
        })?;
        Ok(())
    }

    /// Release a locally held unit immediately and notify server on next sync.
    pub fn release_unit(&mut self, unit: UnitId) -> Result<(), Tier3DriverError> {
        let snap = self.port.snapshot()?;
        let mut want_attach: BTreeSet<UnitId> = read_json_set(&snap, REC_T3_WANT_ATTACH)?;
        let mut want_release: BTreeSet<UnitId> = read_json_set(&snap, REC_T3_WANT_RELEASE)?;
        let mut held = self.held_units()?;
        drop(snap);

        want_attach.remove(&unit);
        want_release.insert(unit.clone());
        held.remove(&unit);
        let held_vec: Vec<UnitId> = held.keys().cloned().collect();
        let mut next_head = self.head.clone();
        next_head.attached_digest = attached_units_digest(&held_vec);

        let records = vec![
            (unit_cut_key(&unit), None),
            (transfer_key(&unit), None),
            (staged_key(&unit), None),
            (
                REC_T3_WANT_ATTACH.into(),
                Some(serde_json::to_vec(&want_attach).unwrap()),
            ),
            (
                REC_T3_WANT_RELEASE.into(),
                Some(serde_json::to_vec(&want_release).unwrap()),
            ),
            (
                REC_T3_HEAD.into(),
                Some(serde_json::to_vec(&next_head).unwrap()),
            ),
        ];
        if let Some(p) = unit.partition() {
            self.port
                .detach_partition_phase_a(&p.canonical_key(), None, records)?;
        } else {
            self.port.commit(Batch {
                row_writes: Vec::new(),
                replace_all_rows: false,
                driver_records: records,
            })?;
        }
        self.head = next_head;
        Ok(())
    }

    /// Save a new action locally in one atomic batch before sending (`LLP 5000.006 §5.1–§5.3`).
    ///
    /// Enforces:
    /// - `TerminalState`,
    /// - `act()`-only kept-refusal cap (`KeptRefusalsCapExceeded`),
    /// - `BacklogFull` (`max_pending`),
    /// - `DurabilityBackpressure` (ONLY when `durability_mode != Ephemeral`!), and
    /// - `UnitCatchupBackpressure` (distinct from `DurabilityBackpressure`!).
    pub fn act(&mut self, action: Tier3Action, salt: Salt) -> Result<u64, Tier3DriverError> {
        if let Some(ref term) = self.head.terminal {
            return Err(Tier3DriverError::Terminal(term.clone()));
        }
        if self.kept_refusals()?.len() >= self.limits.max_kept_refusals {
            return Err(Tier3DriverError::KeptRefusalsCapExceeded);
        }
        if self.pending_actions()?.len() >= self.limits.max_pending {
            return Err(Tier3DriverError::BacklogFull);
        }

        let decided = self.decided_actions()?;
        let held = self.held_units()?;
        let mut durability_pinned = 0usize;
        let mut cut_lag_pinned = 0usize;
        for d in &decided {
            if self.head.durability_mode != DurabilityModeFlag::Ephemeral
                && d.outcome.position > self.head.durable_position
            {
                durability_pinned += 1;
            }
            let behind_any_unit = d.outcome.written_units.iter().any(|wu| {
                held.get(wu)
                    .is_some_and(|cut| *cut < d.outcome.position)
            });
            if behind_any_unit {
                cut_lag_pinned += 1;
            }
        }
        if self.head.durability_mode != DurabilityModeFlag::Ephemeral
            && durability_pinned >= self.limits.max_decided_durability
        {
            return Err(Tier3DriverError::DurabilityBackpressure);
        }
        if cut_lag_pinned >= self.limits.max_cut_lag {
            return Err(Tier3DriverError::UnitCatchupBackpressure);
        }

        let number = self.head.last_saved + 1;
        let op_bytes = action.encode_binary();
        let chain = next_chain(&self.head.last_chain, &salt, &op_bytes);

        let mut next_head = self.head.clone();
        next_head.last_saved = number;
        next_head.last_chain = chain;

        let rec = Tier3PendingRecord {
            number,
            salt,
            action,
            chain,
            prior_told_accepted: None,
        };
        self.port.commit(Batch {
            driver_records: vec![
                (
                    format!("{REC_T3_UNDECIDED_PREFIX}{number:020}"),
                    Some(serde_json::to_vec(&rec).unwrap()),
                ),
                (
                    format!("{REC_T3_CHAIN_PREFIX}{number:020}"),
                    Some(chain.to_vec()),
                ),
                (
                    REC_T3_HEAD.into(),
                    Some(serde_json::to_vec(&next_head).unwrap()),
                ),
            ],
            ..Default::default()
        })?;
        self.head = next_head;
        Ok(number)
    }

    /// Read one unit at explicit `now_ms` honoring `LLP 5000.006` and `LLP 5000.008 D5`:
    /// - Non-destructive read-time `expires_at` filtering (`§3.2`: reversible on clock step-back!),
    /// - Unpublished staged units are NEVER visible (`P15`),
    /// - Layer-1 accepted-behind decided actions (`cut < decision_pos`, `pending = false`) — for
    ///   `CallOp`, applies `outcome.resolved_writes` verbatim without re-executing stateful bytecode,
    /// - Layer-2 undecided actions (`pending = true`) folded in number order with `ClosedForm`
    ///   local evaluation (`P6`: `Behind` units evaluate at their cut) and a collection-scoped
    ///   `NotHeld` causal barrier that never freezes unrelated collections in `Account(actor)`.
    pub fn read_unit(
        &self,
        unit: &UnitId,
        collections: &[&str],
        now_ms: i64,
    ) -> Result<Tier3UnitView, Tier3DriverError> {
        let snap = self.port.snapshot()?;
        let readership = read_readership_map(&snap)?;
        if let Some(p) = unit.partition()
            && let Some(meta) = readership.get(p)
            && meta.expires_at.is_some_and(|exp| now_ms >= exp)
        {
            return Ok(Tier3UnitView {
                coverage: UnitCoverage::NotAttached,
                cut: None,
                rows: BTreeMap::new(),
                pending_keys: BTreeSet::new(),
            });
        }
        let held = read_held_units_map(&snap)?;
        let Some(&unit_cut) = held.get(unit) else {
            return Ok(Tier3UnitView {
                coverage: UnitCoverage::NotAttached,
                cut: None,
                rows: BTreeMap::new(),
                pending_keys: BTreeSet::new(),
            });
        };
        let coverage = if unit_cut == self.head.cut {
            UnitCoverage::Held
        } else {
            UnitCoverage::Behind
        };

        let mut rows = BTreeMap::new();
        for coll in collections {
            let scoped_coll = scoped_collection_name(unit, coll);
            for (k, v) in snap.scan_collection(&scoped_coll)? {
                rows.insert(((*coll).to_owned(), k), v);
            }
        }

        let mut pending_keys = BTreeSet::new();
        let decided_map = snap.list_driver_records(REC_T3_DECIDED_PREFIX)?;
        let mut decided: Vec<Tier3DecidedRecord> = decided_map
            .values()
            .map(|b| serde_json::from_slice(b).map_err(|e| PortError::Corrupt(e.to_string())))
            .collect::<Result<_, _>>()?;
        decided.sort_by_key(|d| d.number);
        for d in &decided {
            if d.outcome.accepted && unit_cut < d.outcome.position {
                if matches!(d.action, Tier3Action::CallOp { .. }) {
                    // Layer-1 `AcceptedBehind` CallOp: pin verbatim `resolved_writes` (`LLP 5000.008 D5`).
                    for rw in &d.outcome.resolved_writes {
                        if resolved_write_matches_unit(unit, rw, &d.outcome.written_units, &rows) {
                            let target = (rw.collection.clone(), rw.key.clone());
                            match &rw.value {
                                Some(v) => {
                                    rows.insert(target, v.clone());
                                }
                                None => {
                                    rows.remove(&target);
                                }
                            }
                        }
                    }
                } else {
                    apply_local_overlay(unit, &d.action, &mut rows, None);
                }
            }
        }

        let pending_map = snap.list_driver_records(REC_T3_UNDECIDED_PREFIX)?;
        let mut pending: Vec<Tier3PendingRecord> = pending_map
            .values()
            .map(|b| serde_json::from_slice(b).map_err(|e| PortError::Corrupt(e.to_string())))
            .collect::<Result<_, _>>()?;
        pending.sort_by_key(|p| p.number);

        // Layer-2 multi-unit CQRS fold with collection-scoped `NotHeld` causal barrier (`LLP 5000.008 D5`).
        let mut overlay_rows: BTreeMap<(PartitionId, String, String), Option<Vec<u8>>> =
            BTreeMap::new();
        let mut local_created_roots: BTreeMap<PartitionId, Option<PartitionId>> = BTreeMap::new();
        let mut blocked_collections: BTreeSet<(PartitionId, String)> = BTreeSet::new();
        let mut blocked_partitions: BTreeSet<PartitionId> = BTreeSet::new();

        for p in &pending {
            match &p.action {
                Tier3Action::CallOp {
                    partitions,
                    op_id,
                    args,
                } => {
                    let Some(op) = self.closed_form_ops.get(op_id) else {
                        for part in partitions {
                            blocked_partitions.insert(part.clone());
                        }
                        continue;
                    };
                    let (touched, written) = op_collection_targets(op, partitions);
                    let is_blocked = partitions.iter().any(|part| blocked_partitions.contains(part))
                        || touched.iter().any(|t| blocked_collections.contains(t));
                    if is_blocked {
                        for wt in written {
                            blocked_collections.insert(wt);
                        }
                        continue;
                    }
                    let roles: Vec<OpRole> = partitions
                        .iter()
                        .map(|part| {
                            local_role_for_op(
                                &self.head.account_id,
                                &readership,
                                &held,
                                &local_created_roots,
                                part,
                                now_ms,
                            )
                        })
                        .collect();
                    let authorized = match op.caller_policy {
                        CallerPolicy::ServiceOnly => false,
                        CallerPolicy::Readers | CallerPolicy::ReadersOrService => {
                            roles.iter().all(|r| *r != OpRole::None)
                        }
                        CallerPolicy::OwnerOnly => {
                            partitions.iter().zip(roles.iter()).all(|(part, r)| match part {
                                PartitionId::Everyone => *r != OpRole::None,
                                _ => *r == OpRole::Owner,
                            })
                        }
                    };
                    if !authorized {
                        continue;
                    }
                    let root_ids: Vec<&str> = partitions
                        .iter()
                        .map(|part| match part {
                            PartitionId::Root { root_id, .. } => root_id.as_str(),
                            _ => "",
                        })
                        .collect();
                    let ctx = OpEvalContext {
                        actor: &self.head.account_id,
                        roles: &roles,
                        partition_root_ids: &root_ids,
                        now_ms,
                        args,
                    };
                    let op_snap = DriverOpSnapshot {
                        snap: &snap,
                        held: &held,
                        readership: &readership,
                        decided: &decided,
                        overlay_rows: &overlay_rows,
                        local_created_roots: &local_created_roots,
                        now_ms,
                        partitions,
                    };
                    match eval_closed_form(op, &ctx, &op_snap) {
                        OpEvalOutcome::Changed(mutations) => {
                            for m in mutations {
                                let target_p = &partitions[m.partition_idx as usize];
                                let encoded = m.value.as_ref().map(Row::encode);
                                overlay_rows.insert(
                                    (target_p.clone(), m.collection.clone(), m.key.clone()),
                                    encoded.clone(),
                                );
                                let hi_seg =
                                    highest_held_segment(&held, target_p, &m.collection);
                                if mutation_matches_unit(
                                    unit,
                                    target_p,
                                    &m.collection,
                                    &m.key,
                                    &rows,
                                    hi_seg,
                                ) {
                                    let target = (m.collection, m.key);
                                    match encoded {
                                        Some(v) => {
                                            rows.insert(target.clone(), v);
                                        }
                                        None => {
                                            rows.remove(&target);
                                        }
                                    }
                                    pending_keys.insert(target);
                                }
                            }
                        }
                        OpEvalOutcome::NotHeld => {
                            for wt in written {
                                blocked_collections.insert(wt);
                            }
                        }
                        OpEvalOutcome::Unchanged | OpEvalOutcome::Refused { .. } => {}
                    }
                }
                other => {
                    let action_colls = non_op_collection_targets(other);
                    let is_blocked = action_colls.iter().any(|(part, coll)| {
                        blocked_partitions.contains(part)
                            || blocked_collections.contains(&(part.clone(), coll.clone()))
                    });
                    if is_blocked {
                        for ac in action_colls {
                            blocked_collections.insert(ac);
                        }
                        continue;
                    }
                    if let Tier3Action::CreateRoot {
                        group,
                        root_id,
                        parent_partition,
                        root_value,
                    } = other
                    {
                        let pid = PartitionId::Root {
                            group: group.clone(),
                            root_id: root_id.clone(),
                        };
                        local_created_roots.insert(pid.clone(), parent_partition.clone());
                        overlay_rows.insert(
                            (pid, group.clone(), root_id.clone()),
                            Some(root_value.clone()),
                        );
                    } else if let Tier3Action::DeleteRoot {
                        partition: pid @ PartitionId::Root { group, root_id },
                    } = other
                    {
                        overlay_rows.insert((pid.clone(), group.clone(), root_id.clone()), None);
                    } else if let Tier3Action::RowWrite {
                        partition,
                        collection,
                        key,
                        value,
                    } = other
                    {
                        overlay_rows.insert(
                            (partition.clone(), collection.clone(), key.clone()),
                            value.clone(),
                        );
                    } else if let Tier3Action::RowOp {
                        partition,
                        op_bytes,
                    } = other
                        && let Ok(op) = Operation::decode(op_bytes)
                    {
                        let base_bytes = read_overlay_or_held_row(
                            &snap,
                            &held,
                            &decided,
                            &overlay_rows,
                            partition,
                            op.collection(),
                            op.key(),
                        );
                        let mut cur = base_bytes.and_then(|b| Row::decode(&b).ok());
                        if op.apply(&mut cur).is_ok() {
                            overlay_rows.insert(
                                (
                                    partition.clone(),
                                    op.collection().to_owned(),
                                    op.key().to_owned(),
                                ),
                                cur.map(|r| r.encode()),
                            );
                        }
                    }
                    apply_local_overlay(unit, other, &mut rows, Some(&mut pending_keys));
                }
            }
        }

        // Non-destructive read-time expiry filter for AccountRoots rows (`LLP 5000.006 §3.2`).
        if unit == &UnitId::AccountRoots {
            let mut expired_keys = Vec::new();
            for (group, root_id) in rows.keys() {
                let pid = PartitionId::Root {
                    group: group.clone(),
                    root_id: root_id.clone(),
                };
                if let Some(meta) = readership.get(&pid)
                    && meta.expires_at.is_some_and(|exp| now_ms >= exp)
                {
                    expired_keys.push((group.clone(), root_id.clone()));
                }
            }
            for k in expired_keys {
                rows.remove(&k);
                pending_keys.remove(&k);
            }
        }

        Ok(Tier3UnitView {
            coverage,
            cut: Some(unit_cut),
            rows,
            pending_keys,
        })
    }

    /// Build the next canonical Tier-3 sync request (zero-bloat steady-state polls using
    /// `attached_version` + `attached_digest` + `behind_units` + stateless `transfers`).
    pub fn prepare_request(&self) -> Result<Tier3SyncRequest, Tier3DriverError> {
        if let Some(ref term) = self.head.terminal {
            return Err(Tier3DriverError::Terminal(term.clone()));
        }
        let snap = self.port.snapshot()?;
        let held = self.held_units()?;
        let held_vec: Vec<UnitId> = held.keys().cloned().collect();
        let digest = attached_units_digest(&held_vec);
        let behind_units: Vec<(UnitId, u64)> = held
            .iter()
            .filter(|(_, cut)| **cut < self.head.cut)
            .map(|(u, cut)| (u.clone(), *cut))
            .collect();
        let want_attach: Vec<UnitId> = read_json_set::<UnitId>(&snap, REC_T3_WANT_ATTACH)?
            .into_iter()
            .collect();
        let want_release: Vec<UnitId> = read_json_set::<UnitId>(&snap, REC_T3_WANT_RELEASE)?
            .into_iter()
            .collect();
        let transfer_map = snap.list_driver_records(REC_T3_TRANSFER_PREFIX)?;
        let mut transfers = Vec::with_capacity(transfer_map.len());
        for bytes in transfer_map.values() {
            transfers.push(
                serde_json::from_slice::<TransferCursor>(bytes)
                    .map_err(|e| PortError::Corrupt(e.to_string()))?,
            );
        }

        let first_number = self.head.frontier + 1;
        let actions: Vec<Tier3SubmittedAction> = self
            .pending_actions()?
            .into_iter()
            .filter(|p| p.number >= first_number)
            .take(self.limits.max_pending)
            .map(|p| Tier3SubmittedAction {
                salt: p.salt,
                action: p.action,
            })
            .collect();

        let attached_units = if self.head.need_resync_attached || self.head.attached_version == 0 {
            held_vec
        } else {
            Vec::new()
        };

        Ok(Tier3SyncRequest {
            incarnation: self.head.incarnation,
            installation: self.head.installation,
            schema_family: self.head.schema_family,
            schema_revision: self.head.schema_revision,
            base: self.head.cut,
            first_number,
            chain: self.head.frontier_chain,
            attached_version: self.head.attached_version,
            attached_digest: digest,
            behind_units,
            attached_units,
            want_attach,
            want_release,
            transfers,
            max_reply_bytes: self.limits.max_reply_bytes,
            page_rows_limit: self.limits.page_rows_limit.max(1),
            actions,
        })
    }

    /// Install a `Tier3SyncReply` atomically into the underlying [`Port`] (`LLP 5000.006`).
    pub fn install_reply(
        &mut self,
        reply: Tier3SyncReply,
        fresh_installation_if_forked: Option<Installation>,
    ) -> Result<Tier3InstallOutcome, Tier3DriverError> {
        match reply {
            Tier3SyncReply::Refused(Tier3Refusal::AttachedResyncRequired { .. }) => {
                let mut next_head = self.head.clone();
                next_head.need_resync_attached = true;
                next_head.attached_version = 0;
                self.port.commit(Batch {
                    driver_records: vec![(
                        REC_T3_HEAD.into(),
                        Some(serde_json::to_vec(&next_head).unwrap()),
                    )],
                    ..Default::default()
                })?;
                self.head = next_head;
                Ok(Tier3InstallOutcome::ResyncAttachedRequired)
            }
            Tier3SyncReply::Refused(Tier3Refusal::DurabilityBackpressure) => {
                Ok(Tier3InstallOutcome::ServerBackpressure)
            }
            Tier3SyncReply::Refused(Tier3Refusal::AccountDeleted) => {
                let term = TerminalState::AccountDeleted;
                self.set_terminal(term.clone(), false)?;
                Ok(Tier3InstallOutcome::Terminal(term))
            }
            Tier3SyncReply::Refused(Tier3Refusal::UpdateRequired(info)) => {
                let term = TerminalState::UpdateRequired(info);
                self.set_terminal(term.clone(), false)?;
                Ok(Tier3InstallOutcome::Terminal(term))
            }
            Tier3SyncReply::Refused(Tier3Refusal::FamilyRetired { min_schema_family }) => {
                // LLP 5000.006 §5.3: convert undecided actions into kept refusals with FAMILY_RETIRED!
                let term = TerminalState::FamilyRetired { min_schema_family };
                self.set_terminal(term.clone(), true)?;
                Ok(Tier3InstallOutcome::Terminal(term))
            }
            Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
                server_incarnation,
                restored_frontier,
                restored_chain,
                preserved_verdicts,
            }) => self.reconcile_restore(
                server_incarnation,
                restored_frontier,
                restored_chain,
                preserved_verdicts,
                fresh_installation_if_forked,
            ),
            Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                matched_verdicts, ..
            }) => self.fork_copied_store(&matched_verdicts, fresh_installation_if_forked),
            Tier3SyncReply::Refused(_) => Err(Tier3DriverError::InvalidReply("sync refused")),
            Tier3SyncReply::Ok(resp) => self.install_ok_response(resp),
        }
    }

    fn set_terminal(
        &mut self,
        term: TerminalState,
        convert_undecided_to_family_retired: bool,
    ) -> Result<(), Tier3DriverError> {
        let mut next_head = self.head.clone();
        next_head.terminal = Some(term);
        let mut driver_records = Vec::new();
        if convert_undecided_to_family_retired {
            for p in self.pending_actions()? {
                driver_records.push((format!("{REC_T3_UNDECIDED_PREFIX}{:020}", p.number), None));
                let kept = Tier3KeptRefusal {
                    number: p.number,
                    reason: reason::FAMILY_RETIRED,
                    app_reason: 0,
                    action: p.action,
                };
                driver_records.push((
                    format!("{REC_T3_REFUSAL_PREFIX}{:020}", p.number),
                    Some(serde_json::to_vec(&kept).unwrap()),
                ));
            }
        }
        driver_records.push((
            REC_T3_HEAD.into(),
            Some(serde_json::to_vec(&next_head).unwrap()),
        ));
        self.port.commit(Batch {
            driver_records,
            ..Default::default()
        })?;
        self.head = next_head;
        Ok(())
    }

    fn reconcile_restore(
        &mut self,
        server_incarnation: u64,
        restored_frontier: u64,
        restored_chain: Chain,
        preserved_verdicts: Vec<Tier3Outcome>,
        fresh_installation_if_forked: Option<Installation>,
    ) -> Result<Tier3InstallOutcome, Tier3DriverError> {
        if server_incarnation == 0 || server_incarnation == self.head.incarnation {
            return Err(Tier3DriverError::InvalidReply(
                "P13: WrongIncarnation must allocate a new incarnation",
            ));
        }

        let snap = self.port.snapshot()?;
        let pending = self.pending_actions()?;
        let decided = self.decided_actions()?;
        let held = self.held_units()?;
        let mut local_chain_match = true;
        if restored_frontier > 0 {
            let expected = snap.get_driver_record(&format!(
                "{REC_T3_CHAIN_PREFIX}{restored_frontier:020}"
            ))?;
            local_chain_match = expected.as_deref() == Some(restored_chain.as_slice());
        }
        drop(snap);

        if restored_frontier > 0 && !local_chain_match {
            // Chain divergence after restore -> P14 copied-store fork!
            let new_inst = fresh_installation_if_forked.ok_or(
                Tier3DriverError::NeedsFreshInstallation(
                    "P14: chain divergence after restore requires fresh installation id",
                ),
            )?;
            let mut next_head = self.head.clone();
            next_head.incarnation = server_incarnation;
            self.head = next_head;
            return self.fork_copied_store(&[], Some(new_inst));
        }

        let mut driver_records: Vec<(String, Option<Vec<u8>>)> = Vec::new();
        // Reset cuts of held units to 0 so all rows re-attach cleanly on new incarnation.
        let mut want_attach = BTreeSet::new();
        for u in held.keys() {
            driver_records.push((unit_cut_key(u), None));
            driver_records.push((transfer_key(u), None));
            driver_records.push((staged_key(u), None));
            want_attach.insert(u.clone());
        }

        if restored_frontier > 0 {
            // Preserve pre-D decided records without renumbering!
            let mut pending_by_num: BTreeMap<u64, Tier3PendingRecord> =
                pending.into_iter().map(|p| (p.number, p)).collect();
            for pv in preserved_verdicts {
                if let Some(p) = pending_by_num.remove(&pv.number) {
                    driver_records
                        .push((format!("{REC_T3_UNDECIDED_PREFIX}{:020}", p.number), None));
                    let dec = Tier3DecidedRecord {
                        number: p.number,
                        salt: p.salt,
                        action: p.action,
                        outcome: pv,
                    };
                    driver_records.push((
                        format!("{REC_T3_DECIDED_PREFIX}{:020}", dec.number),
                        Some(serde_json::to_vec(&dec).unwrap()),
                    ));
                }
            }

            let mut requeued = 0usize;
            for d in decided {
                if d.number > restored_frontier {
                    driver_records
                        .push((format!("{REC_T3_DECIDED_PREFIX}{:020}", d.number), None));
                    pending_by_num.insert(
                        d.number,
                        Tier3PendingRecord {
                            number: d.number,
                            salt: d.salt,
                            action: d.action,
                            chain: d.outcome.chain,
                            prior_told_accepted: Some(d.outcome.accepted),
                        },
                    );
                    requeued += 1;
                }
            }

            let mut chain = restored_chain;
            let mut last_saved = restored_frontier;
            for (num, mut p) in pending_by_num {
                chain = next_chain(&chain, &p.salt, &p.action.encode_binary());
                p.chain = chain;
                last_saved = last_saved.max(num);
                driver_records.push((
                    format!("{REC_T3_UNDECIDED_PREFIX}{num:020}"),
                    Some(serde_json::to_vec(&p).unwrap()),
                ));
                driver_records.push((
                    format!("{REC_T3_CHAIN_PREFIX}{num:020}"),
                    Some(chain.to_vec()),
                ));
            }

            let initial_unit = UnitId::PartitionEager(PartitionId::Account(
                self.head.account_id.clone(),
            ));
            want_attach.remove(&initial_unit);
            driver_records.push((
                unit_cut_key(&initial_unit),
                Some(serde_json::to_vec(&(initial_unit.clone(), 0u64)).unwrap()),
            ));
            let next_head = Tier3DriverHead {
                incarnation: server_incarnation,
                installation: self.head.installation,
                account_id: self.head.account_id.clone(),
                schema_family: self.head.schema_family,
                schema_revision: self.head.schema_revision,
                cut: 0,
                durable_position: 0,
                durability_mode: self.head.durability_mode,
                frontier: restored_frontier,
                last_saved,
                frontier_chain: restored_chain,
                last_chain: chain,
                attached_version: 0,
                attached_digest: attached_units_digest(&[initial_unit]),
                need_resync_attached: true,
                terminal: None,
            };
            driver_records.push((
                REC_T3_WANT_ATTACH.into(),
                Some(serde_json::to_vec(&want_attach).unwrap()),
            ));
            driver_records.push((
                REC_T3_HEAD.into(),
                Some(serde_json::to_vec(&next_head).unwrap()),
            ));
            self.port.commit(Batch {
                row_writes: Vec::new(),
                replace_all_rows: true,
                driver_records,
            })?;
            self.head = next_head;
            return Ok(Tier3InstallOutcome::ServerRestored {
                new_incarnation: server_incarnation,
                preserved_frontier: restored_frontier,
                requeued_post_d: requeued,
            });
        }

        // `restored_frontier == 0`: full replay under new incarnation preserving `prior_told_accepted`.
        let mut to_replay: Vec<(Salt, Tier3Action, Option<bool>)> = Vec::new();
        for d in &decided {
            driver_records.push((format!("{REC_T3_DECIDED_PREFIX}{:020}", d.number), None));
            to_replay.push((d.salt, d.action.clone(), Some(d.outcome.accepted)));
        }
        for p in &pending {
            driver_records.push((format!("{REC_T3_UNDECIDED_PREFIX}{:020}", p.number), None));
            to_replay.push((p.salt, p.action.clone(), p.prior_told_accepted));
        }

        let genesis = genesis_chain(&self.head.installation, server_incarnation);
        let mut chain = genesis;
        driver_records.push((
            format!("{REC_T3_CHAIN_PREFIX}{:020}", 0u64),
            Some(genesis.to_vec()),
        ));
        let requeued = to_replay.len();
        for (idx, (salt, action, prior)) in to_replay.into_iter().enumerate() {
            let number = (idx + 1) as u64;
            chain = next_chain(&chain, &salt, &action.encode_binary());
            let rec = Tier3PendingRecord {
                number,
                salt,
                action,
                chain,
                prior_told_accepted: prior,
            };
            driver_records.push((
                format!("{REC_T3_UNDECIDED_PREFIX}{number:020}"),
                Some(serde_json::to_vec(&rec).unwrap()),
            ));
            driver_records.push((
                format!("{REC_T3_CHAIN_PREFIX}{number:020}"),
                Some(chain.to_vec()),
            ));
        }

        let initial_unit = UnitId::PartitionEager(PartitionId::Account(
            self.head.account_id.clone(),
        ));
        want_attach.remove(&initial_unit);
        driver_records.push((
            unit_cut_key(&initial_unit),
            Some(serde_json::to_vec(&(initial_unit.clone(), 0u64)).unwrap()),
        ));
        let next_head = Tier3DriverHead {
            incarnation: server_incarnation,
            installation: self.head.installation,
            account_id: self.head.account_id.clone(),
            schema_family: self.head.schema_family,
            schema_revision: self.head.schema_revision,
            cut: 0,
            durable_position: 0,
            durability_mode: self.head.durability_mode,
            frontier: 0,
            last_saved: requeued as u64,
            frontier_chain: genesis,
            last_chain: chain,
            attached_version: 0,
            attached_digest: attached_units_digest(&[initial_unit]),
            need_resync_attached: true,
            terminal: None,
        };
        driver_records.push((
            REC_T3_WANT_ATTACH.into(),
            Some(serde_json::to_vec(&want_attach).unwrap()),
        ));
        driver_records.push((
            REC_T3_HEAD.into(),
            Some(serde_json::to_vec(&next_head).unwrap()),
        ));
        self.port.commit(Batch {
            row_writes: Vec::new(),
            replace_all_rows: true,
            driver_records,
        })?;
        self.head = next_head;
        Ok(Tier3InstallOutcome::ServerRestored {
            new_incarnation: server_incarnation,
            preserved_frontier: 0,
            requeued_post_d: requeued,
        })
    }

    fn fork_copied_store(
        &mut self,
        matched_verdicts: &[Tier3Outcome],
        fresh_installation_if_forked: Option<Installation>,
    ) -> Result<Tier3InstallOutcome, Tier3DriverError> {
        let new_inst = fresh_installation_if_forked.ok_or(
            Tier3DriverError::NeedsFreshInstallation(
                "P14: CopiedStore requires a fresh installation id",
            ),
        )?;
        let matched: BTreeSet<u64> = matched_verdicts.iter().map(|v| v.number).collect();
        let pending = self.pending_actions()?;
        let decided = self.decided_actions()?;
        let held = self.held_units()?;

        let mut driver_records: Vec<(String, Option<Vec<u8>>)> = Vec::new();
        for d in &decided {
            driver_records.push((format!("{REC_T3_DECIDED_PREFIX}{:020}", d.number), None));
        }
        let mut remaining = Vec::new();
        for p in pending {
            driver_records.push((format!("{REC_T3_UNDECIDED_PREFIX}{:020}", p.number), None));
            if !matched.contains(&p.number) {
                remaining.push(p);
            }
        }
        let mut want_attach = BTreeSet::new();
        for u in held.keys() {
            driver_records.push((unit_cut_key(u), None));
            driver_records.push((transfer_key(u), None));
            driver_records.push((staged_key(u), None));
            want_attach.insert(u.clone());
        }

        let genesis = genesis_chain(&new_inst, self.head.incarnation);
        let mut chain = genesis;
        driver_records.push((
            format!("{REC_T3_CHAIN_PREFIX}{:020}", 0u64),
            Some(genesis.to_vec()),
        ));
        let requeued = remaining.len();
        for (idx, mut p) in remaining.into_iter().enumerate() {
            let number = (idx + 1) as u64;
            p.salt[0] ^= 0xA5;
            p.salt[7] = p.salt[7].wrapping_add((idx as u8) + 1);
            chain = next_chain(&chain, &p.salt, &p.action.encode_binary());
            let rec = Tier3PendingRecord {
                number,
                salt: p.salt,
                action: p.action,
                chain,
                prior_told_accepted: None,
            };
            driver_records.push((
                format!("{REC_T3_UNDECIDED_PREFIX}{number:020}"),
                Some(serde_json::to_vec(&rec).unwrap()),
            ));
            driver_records.push((
                format!("{REC_T3_CHAIN_PREFIX}{number:020}"),
                Some(chain.to_vec()),
            ));
        }

        let initial_unit = UnitId::PartitionEager(PartitionId::Account(
            self.head.account_id.clone(),
        ));
        want_attach.remove(&initial_unit);
        driver_records.push((
            unit_cut_key(&initial_unit),
            Some(serde_json::to_vec(&(initial_unit.clone(), 0u64)).unwrap()),
        ));
        let next_head = Tier3DriverHead {
            incarnation: self.head.incarnation,
            installation: new_inst,
            account_id: self.head.account_id.clone(),
            schema_family: self.head.schema_family,
            schema_revision: self.head.schema_revision,
            cut: 0,
            durable_position: 0,
            durability_mode: self.head.durability_mode,
            frontier: 0,
            last_saved: requeued as u64,
            frontier_chain: genesis,
            last_chain: chain,
            attached_version: 0,
            attached_digest: attached_units_digest(&[initial_unit]),
            need_resync_attached: true,
            terminal: None,
        };
        driver_records.push((
            REC_T3_WANT_ATTACH.into(),
            Some(serde_json::to_vec(&want_attach).unwrap()),
        ));
        driver_records.push((
            REC_T3_HEAD.into(),
            Some(serde_json::to_vec(&next_head).unwrap()),
        ));
        self.port.commit(Batch {
            row_writes: Vec::new(),
            replace_all_rows: true,
            driver_records,
        })?;
        self.head = next_head;
        Ok(Tier3InstallOutcome::CopiedStoreForked {
            new_installation: new_inst,
            requeued_actions: requeued,
        })
    }

    fn install_ok_response(
        &mut self,
        resp: snapback6_wire::tier3_wire::Tier3SyncResponse,
    ) -> Result<Tier3InstallOutcome, Tier3DriverError> {
        if resp.installation != self.head.installation {
            return Err(Tier3DriverError::InvalidReply("installation mismatch"));
        }
        if resp.incarnation != self.head.incarnation {
            return Err(Tier3DriverError::InvalidReply("incarnation mismatch"));
        }
        if resp.base != self.head.cut {
            return Err(Tier3DriverError::InvalidReply("base mismatch"));
        }
        if resp.position < self.head.cut
            || resp.durable_position < self.head.durable_position
            || resp.frontier < self.head.frontier
            || resp.durable_position > resp.position
        {
            return Err(Tier3DriverError::InvalidReply("P8 monotonicity violation"));
        }

        let snap = self.port.snapshot()?;
        let mut held = self.held_units()?;
        let mut want_attach: BTreeSet<UnitId> = read_json_set(&snap, REC_T3_WANT_ATTACH)?;
        let pending_by_num: BTreeMap<u64, Tier3PendingRecord> = self
            .pending_actions()?
            .into_iter()
            .map(|p| (p.number, p))
            .collect();
        let existing_decided = self.decided_actions()?;

        let mut row_writes: Vec<(String, String, Option<Vec<u8>>)> = Vec::new();
        let mut driver_records: Vec<(String, Option<Vec<u8>>)> = Vec::new();
        let mut changed_verdicts = 0usize;

        // 1. Apply outcomes, keep refusals, record changed verdicts after restore!
        let mut new_decided = Vec::new();
        for out in &resp.outcomes {
            driver_records.push((
                format!("{REC_T3_CHAIN_PREFIX}{:020}", out.number),
                Some(out.chain.to_vec()),
            ));
            if let Some(p) = pending_by_num.get(&out.number) {
                driver_records.push((format!("{REC_T3_UNDECIDED_PREFIX}{:020}", out.number), None));
                if let Some(prior_acc) = p.prior_told_accepted
                    && prior_acc != out.accepted
                {
                    let cv = Tier3ChangedVerdict {
                        number: out.number,
                        prior_accepted: prior_acc,
                        new_accepted: out.accepted,
                        action: p.action.clone(),
                    };
                    driver_records.push((
                        format!("{REC_T3_CHANGED_VERDICT_PREFIX}{:020}", out.number),
                        Some(serde_json::to_vec(&cv).unwrap()),
                    ));
                    changed_verdicts += 1;
                }
                if !out.accepted {
                    let kept = Tier3KeptRefusal {
                        number: out.number,
                        reason: out.reason,
                        app_reason: out.app_reason,
                        action: p.action.clone(),
                    };
                    driver_records.push((
                        format!("{REC_T3_REFUSAL_PREFIX}{:020}", out.number),
                        Some(serde_json::to_vec(&kept).unwrap()),
                    ));
                }
                new_decided.push(Tier3DecidedRecord {
                    number: out.number,
                    salt: p.salt,
                    action: p.action.clone(),
                    outcome: out.clone(),
                });
            }
        }

        // 2. Directory deltas + detached partitions (`LLP 5000.006 §3.2` 3-phase pipeline!).
        let mut to_detach_partitions: BTreeSet<PartitionId> =
            resp.detached_partitions.iter().cloned().collect();
        for dd in &resp.directory_deltas {
            if dd.attached {
                let meta = ReadershipMeta {
                    partition: dd.partition.clone(),
                    parent_partition: dd.parent_partition.clone(),
                    role: dd.role,
                    expires_at: dd.expires_at,
                    order_key: dd.order_key,
                };
                driver_records.push((
                    readership_key(&dd.partition),
                    Some(serde_json::to_vec(&meta).unwrap()),
                ));
            } else {
                to_detach_partitions.insert(dd.partition.clone());
            }
        }

        // Prepare Phase-A detach-first records per revoked partition (executed BEFORE Phase-B advance!).
        let mut phase_a_detaches: Vec<PhaseADetachSpec> = Vec::new();
        let mut needs_pre_phase_a = false;
        for p in &to_detach_partitions {
            let mut p_records: Vec<(String, Option<Vec<u8>>)> = Vec::new();
            p_records.push((readership_key(p), None));
            let drop_units: Vec<UnitId> = held
                .keys()
                .filter(|u| u.partition() == Some(p))
                .cloned()
                .collect();
            for u in drop_units {
                held.remove(&u);
                p_records.push((unit_cut_key(&u), None));
                p_records.push((transfer_key(&u), None));
                p_records.push((staged_key(&u), None));
            }
            want_attach.retain(|u| u.partition() != Some(p));
            p_records.push((
                format!("sb6/t3/detached/{}", p.canonical_key()),
                Some(resp.position.to_be_bytes().to_vec()),
            ));
            let root_removal = match p {
                PartitionId::Root { group, root_id } => Some((
                    scoped_collection_name(&UnitId::AccountRoots, group),
                    root_id.clone(),
                )),
                _ => None,
            };
            if pending_by_num
                .values()
                .any(|pend| action_touches_partition(&pend.action, p))
            {
                needs_pre_phase_a = true;
            }
            phase_a_detaches.push((p.canonical_key(), root_removal, p_records));
        }

        // 3. Apply unit deltas!
        let mut delta_units = BTreeSet::new();
        for ud in &resp.unit_deltas {
            if let Some(prev_cut) = held.get_mut(&ud.unit) {
                if ud.cut < *prev_cut {
                    return Err(Tier3DriverError::InvalidReply("P8: unit cut regressed"));
                }
                *prev_cut = ud.cut;
                delta_units.insert(ud.unit.clone());
                driver_records.push((
                    unit_cut_key(&ud.unit),
                    Some(serde_json::to_vec(&(ud.unit.clone(), ud.cut)).unwrap()),
                ));
                for rd in &ud.rows {
                    row_writes.push((
                        scoped_collection_name(&ud.unit, &rd.collection),
                        rd.key.clone(),
                        rd.value.clone(),
                    ));
                }
            }
        }
        let deferred_set: BTreeSet<&UnitId> = resp.deferred_units.iter().collect();
        for (u, cut) in &mut held {
            if !delta_units.contains(u) && !deferred_set.contains(u) {
                *cut = resp.position;
                driver_records.push((
                    unit_cut_key(u),
                    Some(serde_json::to_vec(&(u.clone(), *cut)).unwrap()),
                ));
            }
        }

        // 4. Apply staged pages (unpublished rows stay invisible in `sb6/t3/staged/` until `publish == true`!).
        //    Published units are handed to `commit_phase_b` as whole unit replacements (`Replace(Page)` in Exact3!).
        let mut published_units = Vec::new();
        let mut published_unit_rows: Vec<PublishedUnitRows> = Vec::new();
        for page in &resp.staged_pages {
            apply_staged_page_into_batch(
                &snap,
                page,
                &mut held,
                &mut want_attach,
                &mut published_unit_rows,
                &mut driver_records,
                &mut published_units,
            )?;
        }

        // 5. Dual-pin decided record retention (`LLP 5000.006 §5.1`).
        let mut all_decided = existing_decided;
        all_decided.extend(new_decided);
        for d in all_decided {
            let durability_pin = resp.durability_mode != DurabilityModeFlag::Ephemeral
                && d.outcome.position > resp.durable_position;
            let cut_pin = d
                .outcome
                .written_units
                .iter()
                .any(|wu| held.get(wu).is_some_and(|cut| *cut < d.outcome.position));
            if durability_pin || cut_pin {
                driver_records.push((
                    format!("{REC_T3_DECIDED_PREFIX}{:020}", d.number),
                    Some(serde_json::to_vec(&d).unwrap()),
                ));
            } else {
                driver_records.push((format!("{REC_T3_DECIDED_PREFIX}{:020}", d.number), None));
            }
        }

        drop(snap);

        // Execute strictly ordered `LLP 5000.006 §3.2` 3-phase commit pipeline:
        // Step 0: Pre-Phase-A (`Keep <= 4 MiB`) if detaching partitions intersect pending overlays.
        if needs_pre_phase_a {
            self.port.pre_phase_a_cleanup(
                Vec::new(),
                vec![(
                    "sb6/t3/pre_phase_a_demoted".into(),
                    Some(resp.position.to_be_bytes().to_vec()),
                )],
            )?;
        }
        // Step 1: Phase-A detach-first (`Keep <= 4,096 B` per revoked partition, BEFORE advancing `C`!).
        for (pkey, root_rem, p_records) in phase_a_detaches {
            self.port
                .detach_partition_phase_a(&pkey, root_rem, p_records)?;
        }

        // Step 2: Phase-B atomic publish + surviving deltas + `SourceState::Advance` (`C_old -> C_new`)!
        let old_cut = self.head.cut;
        let next_head = Tier3DriverHead {
            incarnation: self.head.incarnation,
            installation: self.head.installation,
            account_id: self.head.account_id.clone(),
            schema_family: self.head.schema_family,
            schema_revision: self.head.schema_revision,
            cut: resp.position,
            durable_position: resp.durable_position,
            durability_mode: resp.durability_mode,
            frontier: resp.frontier,
            last_saved: self.head.last_saved,
            frontier_chain: resp.chain,
            last_chain: self.head.last_chain,
            attached_version: resp.attached_version,
            attached_digest: resp.attached_digest,
            need_resync_attached: false,
            terminal: self.head.terminal.clone(),
        };
        driver_records.push((
            REC_T3_WANT_ATTACH.into(),
            Some(serde_json::to_vec(&want_attach).unwrap()),
        ));
        driver_records.push((REC_T3_WANT_RELEASE.into(), Some(b"[]".to_vec())));
        driver_records.push((
            REC_T3_HEAD.into(),
            Some(serde_json::to_vec(&next_head).unwrap()),
        ));

        self.port.commit_phase_b(
            old_cut,
            resp.position,
            published_unit_rows,
            row_writes,
            driver_records,
        )?;
        self.head = next_head;

        Ok(Tier3InstallOutcome::Applied {
            cut: self.head.cut,
            durable_position: self.head.durable_position,
            published_units,
            detached_partitions: to_detach_partitions.into_iter().collect(),
            deferred_units: resp.deferred_units,
            changed_verdicts,
        })
    }
}

fn apply_staged_page_into_batch<S: Snapshot>(
    snap: &S,
    page: &StagedPage,
    held: &mut BTreeMap<UnitId, u64>,
    want_attach: &mut BTreeSet<UnitId>,
    published_unit_rows: &mut Vec<PublishedUnitRows>,
    driver_records: &mut Vec<DriverRecordWrite>,
    published_units: &mut Vec<UnitId>,
) -> Result<(), Tier3DriverError> {
    if page.restart_required {
        driver_records.push((staged_key(&page.unit), None));
        driver_records.push((transfer_key(&page.unit), None));
        want_attach.insert(page.unit.clone());
        return Ok(());
    }

    let mut staged_rows: BTreeMap<(String, String), Vec<u8>> = match snap
        .get_driver_record(&staged_key(&page.unit))?
    {
        Some(bytes) => {
            let buf: StagedUnitBuffer =
                serde_json::from_slice(&bytes).map_err(|e| PortError::Corrupt(e.to_string()))?;
            buf.rows
                .into_iter()
                .map(|(c, k, v)| ((c, k), v))
                .collect()
        }
        None => BTreeMap::new(),
    };
    for (c, k, v) in &page.rows {
        staged_rows.insert((c.clone(), k.clone()), v.clone());
    }
    for (c, k) in &page.tombstones {
        staged_rows.remove(&(c.clone(), k.clone()));
    }

    if page.publish {
        driver_records.push((staged_key(&page.unit), None));
        driver_records.push((transfer_key(&page.unit), None));
        driver_records.push((
            unit_cut_key(&page.unit),
            Some(serde_json::to_vec(&(page.unit.clone(), page.target_cut)).unwrap()),
        ));
        let rows: Vec<(String, String, Vec<u8>)> = staged_rows
            .into_iter()
            .map(|((c, k), v)| (scoped_collection_name(&page.unit, &c), k, v))
            .collect();
        published_unit_rows.push((page.unit.canonical_key(), rows));
        held.insert(page.unit.clone(), page.target_cut);
        want_attach.remove(&page.unit);
        published_units.push(page.unit.clone());
    } else {
        let buf = StagedUnitBuffer {
            unit: page.unit.clone(),
            target_cut: page.target_cut,
            rows: staged_rows
                .into_iter()
                .map(|((c, k), v)| (c, k, v))
                .collect(),
        };
        driver_records.push((
            staged_key(&page.unit),
            Some(serde_json::to_vec(&buf).unwrap()),
        ));
        if let Some(cur) = &page.next_cursor {
            driver_records.push((
                transfer_key(&page.unit),
                Some(serde_json::to_vec(cur).unwrap()),
            ));
            want_attach.remove(&page.unit);
        }
    }
    Ok(())
}

fn action_touches_partition(action: &Tier3Action, target: &PartitionId) -> bool {
    match action {
        Tier3Action::RowWrite { partition, .. }
        | Tier3Action::RowOp { partition, .. }
        | Tier3Action::GrantMember { partition, .. }
        | Tier3Action::RevokeMember { partition, .. }
        | Tier3Action::LeavePartition { partition }
        | Tier3Action::DeleteRoot { partition }
        | Tier3Action::ConditionalBackfill { partition, .. } => partition == target,
        Tier3Action::CreateRoot {
            parent_partition, ..
        } => parent_partition.as_ref() == Some(target),
        Tier3Action::CallOp { partitions, .. } => partitions.iter().any(|p| p == target),
    }
}

fn read_held_units_map<S: Snapshot>(snap: &S) -> Result<BTreeMap<UnitId, u64>, Tier3DriverError> {
    let map = snap.list_driver_records(REC_T3_UNIT_CUT_PREFIX)?;
    let mut out = BTreeMap::new();
    for bytes in map.values() {
        let (u, cut): (UnitId, u64) =
            serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?;
        out.insert(u, cut);
    }
    Ok(out)
}

fn read_readership_map<S: Snapshot>(
    snap: &S,
) -> Result<BTreeMap<PartitionId, ReadershipMeta>, Tier3DriverError> {
    let map = snap.list_driver_records(REC_T3_READERSHIP_PREFIX)?;
    let mut out = BTreeMap::new();
    for bytes in map.values() {
        let meta: ReadershipMeta =
            serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?;
        out.insert(meta.partition.clone(), meta);
    }
    Ok(out)
}

fn highest_held_segment(
    held: &BTreeMap<UnitId, u64>,
    partition: &PartitionId,
    collection: &str,
) -> Option<u32> {
    held.keys()
        .filter_map(|u| match u {
            UnitId::Segment {
                partition: sp,
                collection: sc,
                segment_index,
            } if sp == partition && sc == collection => Some(*segment_index),
            _ => None,
        })
        .max()
}

fn resolved_write_matches_unit(
    unit: &UnitId,
    rw: &ResolvedRowWrite,
    written_units: &[UnitId],
    existing_rows: &BTreeMap<(String, String), Vec<u8>>,
) -> bool {
    let is_root = matches!(
        &rw.partition,
        PartitionId::Root { group, root_id } if rw.collection == *group && rw.key == *root_id
    );
    match unit {
        UnitId::AccountRoots => is_root,
        UnitId::PartitionEager(p) => {
            &rw.partition == p
                && !is_root
                && (written_units.is_empty() || written_units.contains(unit))
        }
        UnitId::Segment {
            partition,
            collection,
            segment_index,
        } => {
            if &rw.partition != partition
                || &rw.collection != collection
                || is_root
                || !written_units.contains(unit)
            {
                return false;
            }
            if existing_rows.contains_key(&(rw.collection.clone(), rw.key.clone())) {
                return true;
            }
            let max_seg = written_units
                .iter()
                .filter_map(|u| match u {
                    UnitId::Segment {
                        partition: up,
                        collection: uc,
                        segment_index: s,
                    } if up == partition && uc == collection => Some(*s),
                    _ => None,
                })
                .max();
            max_seg == Some(*segment_index)
        }
    }
}

fn mutation_matches_unit(
    unit: &UnitId,
    partition: &PartitionId,
    collection: &str,
    key: &str,
    existing_rows: &BTreeMap<(String, String), Vec<u8>>,
    highest_held_seg: Option<u32>,
) -> bool {
    let is_root = matches!(
        partition,
        PartitionId::Root { group, root_id } if collection == group && key == root_id
    );
    match unit {
        UnitId::AccountRoots => is_root,
        UnitId::PartitionEager(p) => partition == p && !is_root && highest_held_seg.is_none(),
        UnitId::Segment {
            partition: sp,
            collection: sc,
            segment_index,
        } => {
            if partition != sp || collection != sc || is_root {
                return false;
            }
            existing_rows.contains_key(&(collection.to_owned(), key.to_owned()))
                || highest_held_seg == Some(*segment_index)
        }
    }
}

type CollectionTarget = (PartitionId, String);

/// Returns `(all_touched_targets, written_targets)` as `(PartitionId, collection)` pairs
/// for collection-scoped causal barrier tracking (`LLP 5000.008 D5`).
fn op_collection_targets(
    op: &ClosedFormOp,
    partitions: &[PartitionId],
) -> (Vec<CollectionTarget>, Vec<CollectionTarget>) {
    let mut slot_targets: [Option<(PartitionId, String)>; 8] = Default::default();
    let mut touched = Vec::new();
    let mut written = Vec::new();
    for instr in &op.code {
        match instr {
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
                if let (Some(p), Some(s)) = (
                    partitions.get(*partition_idx as usize),
                    slot_targets.get_mut(*slot as usize),
                ) {
                    let pair = (p.clone(), collection.clone());
                    if !touched.contains(&pair) {
                        touched.push(pair.clone());
                    }
                    *s = Some(pair);
                }
            }
            OpInstr::BindRoot {
                slot,
                partition_idx,
            } => {
                if let (Some(p @ PartitionId::Root { group, .. }), Some(s)) = (
                    partitions.get(*partition_idx as usize),
                    slot_targets.get_mut(*slot as usize),
                ) {
                    let pair = (p.clone(), group.clone());
                    if !touched.contains(&pair) {
                        touched.push(pair.clone());
                    }
                    *s = Some(pair);
                }
            }
            OpInstr::WritePut { slot, .. }
            | OpInstr::WriteSet { slot, .. }
            | OpInstr::WriteJoin { slot, .. }
            | OpInstr::WriteRemove { slot } => {
                if let Some(Some(pair)) = slot_targets.get(*slot as usize)
                    && !written.contains(pair)
                {
                    written.push(pair.clone());
                }
            }
            _ => {}
        }
    }
    (touched, written)
}

fn non_op_collection_targets(action: &Tier3Action) -> Vec<(PartitionId, String)> {
    match action {
        Tier3Action::RowWrite {
            partition,
            collection,
            ..
        } => vec![(partition.clone(), collection.clone())],
        Tier3Action::RowOp {
            partition,
            op_bytes,
        } => Operation::decode(op_bytes)
            .map(|op| vec![(partition.clone(), op.collection().to_owned())])
            .unwrap_or_default(),
        Tier3Action::CreateRoot { group, root_id, .. } => vec![(
            PartitionId::Root {
                group: group.clone(),
                root_id: root_id.clone(),
            },
            group.clone(),
        )],
        Tier3Action::DeleteRoot {
            partition: p @ PartitionId::Root { group, .. },
        } => vec![(p.clone(), group.clone())],
        _ => Vec::new(),
    }
}

fn local_role_for_op(
    account_id: &str,
    readership: &BTreeMap<PartitionId, ReadershipMeta>,
    held: &BTreeMap<UnitId, u64>,
    local_created_roots: &BTreeMap<PartitionId, Option<PartitionId>>,
    p: &PartitionId,
    now_ms: i64,
) -> OpRole {
    match p {
        PartitionId::Account(owner) if owner == account_id => OpRole::Owner,
        PartitionId::Everyone => OpRole::Member,
        PartitionId::Root { .. } => {
            if local_created_roots.contains_key(p) {
                return OpRole::Owner;
            }
            let mut cur = p.clone();
            let mut best = OpRole::None;
            for _ in 0..4 {
                if let Some(meta) = readership.get(&cur) {
                    if meta.expires_at.is_none_or(|exp| now_ms < exp) {
                        match meta.role {
                            Some(Role::Owner) => return OpRole::Owner,
                            Some(Role::Member) => best = OpRole::Member,
                            None => {}
                        }
                    }
                    if let Some(parent) = &meta.parent_partition {
                        cur = parent.clone();
                        continue;
                    }
                }
                break;
            }
            if best != OpRole::None {
                return best;
            }
            if held.keys().any(|u| u.partition() == Some(p)) {
                OpRole::Member
            } else {
                OpRole::None
            }
        }
        _ => OpRole::None,
    }
}

fn read_single_unit_row_with_layer1<S: Snapshot>(
    snap: &S,
    unit: &UnitId,
    unit_cut: u64,
    decided: &[Tier3DecidedRecord],
    collection: &str,
    key: &str,
) -> Option<Vec<u8>> {
    let scoped = scoped_collection_name(unit, collection);
    let mut cur = snap.get_row(&scoped, key).ok().flatten();
    let target = (collection.to_owned(), key.to_owned());
    for d in decided {
        if !d.outcome.accepted || unit_cut >= d.outcome.position {
            continue;
        }
        if matches!(d.action, Tier3Action::CallOp { .. }) {
            for rw in &d.outcome.resolved_writes {
                if rw.collection == collection && rw.key == key {
                    let is_root = matches!(
                        &rw.partition,
                        PartitionId::Root { group, root_id } if rw.collection == *group && rw.key == *root_id
                    );
                    let matches_u = match unit {
                        UnitId::AccountRoots => is_root,
                        UnitId::PartitionEager(p) => {
                            &rw.partition == p
                                && !is_root
                                && (d.outcome.written_units.is_empty()
                                    || d.outcome.written_units.contains(unit))
                        }
                        UnitId::Segment {
                            partition,
                            collection: sc,
                            ..
                        } => {
                            &rw.partition == partition
                                && sc == collection
                                && !is_root
                                && d.outcome.written_units.contains(unit)
                        }
                    };
                    if matches_u {
                        cur = rw.value.clone();
                    }
                }
            }
        } else {
            let mut single = BTreeMap::new();
            if let Some(v) = cur.take() {
                single.insert(target.clone(), v);
            }
            apply_local_overlay(unit, &d.action, &mut single, None);
            cur = single.remove(&target);
        }
    }
    cur
}

fn read_overlay_or_held_row<S: Snapshot>(
    snap: &S,
    held: &BTreeMap<UnitId, u64>,
    decided: &[Tier3DecidedRecord],
    overlay_rows: &BTreeMap<(PartitionId, String, String), Option<Vec<u8>>>,
    partition: &PartitionId,
    collection: &str,
    key: &str,
) -> Option<Vec<u8>> {
    if let Some(ov) = overlay_rows.get(&(partition.clone(), collection.to_owned(), key.to_owned())) {
        return ov.clone();
    }
    let is_root = matches!(
        partition,
        PartitionId::Root { group, root_id } if group == collection && root_id == key
    );
    if is_root {
        let cut = *held.get(&UnitId::AccountRoots)?;
        return read_single_unit_row_with_layer1(
            snap,
            &UnitId::AccountRoots,
            cut,
            decided,
            collection,
            key,
        );
    }
    let eager_u = UnitId::PartitionEager(partition.clone());
    if let Some(&cut) = held.get(&eager_u)
        && let Some(v) =
            read_single_unit_row_with_layer1(snap, &eager_u, cut, decided, collection, key)
    {
        return Some(v);
    }
    for (u, &cut) in held {
        if let UnitId::Segment {
            partition: sp,
            collection: sc,
            ..
        } = u
            && sp == partition
            && sc == collection
            && let Some(v) =
                read_single_unit_row_with_layer1(snap, u, cut, decided, collection, key)
        {
            return Some(v);
        }
    }
    None
}

struct DriverOpSnapshot<'a, S: Snapshot> {
    snap: &'a S,
    held: &'a BTreeMap<UnitId, u64>,
    readership: &'a BTreeMap<PartitionId, ReadershipMeta>,
    decided: &'a [Tier3DecidedRecord],
    overlay_rows: &'a BTreeMap<(PartitionId, String, String), Option<Vec<u8>>>,
    local_created_roots: &'a BTreeMap<PartitionId, Option<PartitionId>>,
    now_ms: i64,
    partitions: &'a [PartitionId],
}

impl<S: Snapshot> OpSnapshot for DriverOpSnapshot<'_, S> {
    fn read_row(
        &self,
        partition_idx: u8,
        collection: &str,
        key: &str,
        optimistic_fresh: bool,
    ) -> OpSlotLookup {
        let Some(p) = self.partitions.get(partition_idx as usize) else {
            return OpSlotLookup::NotHeld;
        };
        if let Some(meta) = self.readership.get(p)
            && meta.expires_at.is_some_and(|exp| self.now_ms >= exp)
        {
            return OpSlotLookup::NotHeld;
        }
        if let Some(ov) = self
            .overlay_rows
            .get(&(p.clone(), collection.to_owned(), key.to_owned()))
        {
            return OpSlotLookup::Held(ov.as_ref().and_then(|b| Row::decode(b).ok()));
        }
        let is_root = matches!(
            p,
            PartitionId::Root { group, root_id } if group == collection && root_id == key
        );
        if is_root {
            let Some(&cut) = self.held.get(&UnitId::AccountRoots) else {
                return OpSlotLookup::NotHeld;
            };
            let bytes = read_single_unit_row_with_layer1(
                self.snap,
                &UnitId::AccountRoots,
                cut,
                self.decided,
                collection,
                key,
            );
            return OpSlotLookup::Held(bytes.and_then(|b| Row::decode(&b).ok()));
        }
        let eager_u = UnitId::PartitionEager(p.clone());
        let has_eager = self.held.contains_key(&eager_u);
        let held_segs: Vec<(&UnitId, u64)> = self
            .held
            .iter()
            .filter_map(|(u, &cut)| match u {
                UnitId::Segment {
                    partition: sp,
                    collection: sc,
                    ..
                } if sp == p && sc == collection => Some((u, cut)),
                _ => None,
            })
            .collect();
        if !has_eager && held_segs.is_empty() {
            return OpSlotLookup::NotHeld;
        }
        if !held_segs.is_empty() {
            for (su, cut) in &held_segs {
                if let Some(bytes) = read_single_unit_row_with_layer1(
                    self.snap,
                    su,
                    *cut,
                    self.decided,
                    collection,
                    key,
                ) {
                    return OpSlotLookup::Held(Row::decode(&bytes).ok());
                }
            }
            // Partially-held lazy collection miss: `BindFreshRow` stays optimistic, existing-row
            // read conservatively returns `NotHeld` (`LLP 5000.008 D5`)!
            return if optimistic_fresh {
                OpSlotLookup::Held(None)
            } else {
                OpSlotLookup::NotHeld
            };
        }
        // Eager unit is held (at `Held` OR `Behind` cut per `P6`!):
        let cut = self.held[&eager_u];
        let bytes = read_single_unit_row_with_layer1(
            self.snap,
            &eager_u,
            cut,
            self.decided,
            collection,
            key,
        );
        OpSlotLookup::Held(bytes.and_then(|b| Row::decode(&b).ok()))
    }

    fn read_root(&self, partition_idx: u8) -> Option<(String, String, OpSlotLookup)> {
        let p @ PartitionId::Root { group, root_id } =
            self.partitions.get(partition_idx as usize)?
        else {
            return None;
        };
        if let Some(meta) = self.readership.get(p)
            && meta.expires_at.is_some_and(|exp| self.now_ms >= exp)
        {
            return Some((group.clone(), root_id.clone(), OpSlotLookup::NotHeld));
        }
        if let Some(ov) = self
            .overlay_rows
            .get(&(p.clone(), group.clone(), root_id.clone()))
        {
            return Some((
                group.clone(),
                root_id.clone(),
                OpSlotLookup::Held(ov.as_ref().and_then(|b| Row::decode(b).ok())),
            ));
        }
        let Some(&cut) = self.held.get(&UnitId::AccountRoots) else {
            return Some((group.clone(), root_id.clone(), OpSlotLookup::NotHeld));
        };
        let bytes = read_single_unit_row_with_layer1(
            self.snap,
            &UnitId::AccountRoots,
            cut,
            self.decided,
            group,
            root_id,
        );
        Some((
            group.clone(),
            root_id.clone(),
            OpSlotLookup::Held(bytes.and_then(|b| Row::decode(&b).ok())),
        ))
    }

    fn read_parent_root(&self, partition_idx: u8) -> OpSlotLookup {
        let Some(p) = self.partitions.get(partition_idx as usize) else {
            return OpSlotLookup::NotHeld;
        };
        let parent_opt = if let Some(lp) = self.local_created_roots.get(p) {
            Some(lp.as_ref())
        } else {
            self.readership.get(p).map(|m| m.parent_partition.as_ref())
        };
        let Some(parent_ref) = parent_opt else {
            return OpSlotLookup::NotHeld;
        };
        let Some(parent) = parent_ref else {
            return OpSlotLookup::Held(None);
        };
        // Non-disclosure (`LLP 5000 §8.4`): if this viewer does not hold active readership on the
        // parent partition, `BindParentRoot` evaluates as absent (`Held(None)`), matching server!
        let parent_readable = self.local_created_roots.contains_key(parent)
            || self
                .readership
                .get(parent)
                .is_some_and(|m| m.expires_at.is_none_or(|exp| self.now_ms < exp));
        if !parent_readable {
            return OpSlotLookup::Held(None);
        }
        let PartitionId::Root { group, root_id } = parent else {
            return OpSlotLookup::Held(None);
        };
        if let Some(ov) = self
            .overlay_rows
            .get(&(parent.clone(), group.clone(), root_id.clone()))
        {
            return OpSlotLookup::Held(ov.as_ref().and_then(|b| Row::decode(b).ok()));
        }
        let Some(&cut) = self.held.get(&UnitId::AccountRoots) else {
            return OpSlotLookup::NotHeld;
        };
        let bytes = read_single_unit_row_with_layer1(
            self.snap,
            &UnitId::AccountRoots,
            cut,
            self.decided,
            group,
            root_id,
        );
        OpSlotLookup::Held(bytes.and_then(|b| Row::decode(&b).ok()))
    }
}

fn apply_local_overlay(
    unit: &UnitId,
    action: &Tier3Action,
    rows: &mut BTreeMap<(String, String), Vec<u8>>,
    mut pending: Option<&mut BTreeSet<(String, String)>>,
) {
    match action {
        Tier3Action::RowWrite {
            partition,
            collection,
            key,
            value,
        } => {
            if unit.partition() != Some(partition) {
                return;
            }
            let target = (collection.clone(), key.clone());
            match value {
                Some(v) => {
                    rows.insert(target.clone(), v.clone());
                }
                None => {
                    rows.remove(&target);
                }
            }
            if let Some(ref mut p) = pending {
                p.insert(target);
            }
        }
        Tier3Action::RowOp {
            partition,
            op_bytes,
        } => {
            if unit.partition() != Some(partition) {
                return;
            }
            let Ok(op) = Operation::decode(op_bytes) else {
                return;
            };
            let target = (op.collection().to_owned(), op.key().to_owned());
            let mut cur = rows.get(&target).and_then(|b| Row::decode(b).ok());
            if op.apply(&mut cur).is_ok() {
                match cur {
                    Some(r) => {
                        rows.insert(target.clone(), r.encode());
                    }
                    None => {
                        rows.remove(&target);
                    }
                }
                if let Some(ref mut p) = pending {
                    p.insert(target);
                }
            }
        }
        Tier3Action::CreateRoot {
            group,
            root_id,
            root_value,
            ..
        } => {
            if unit != &UnitId::AccountRoots {
                return;
            }
            let target = (group.clone(), root_id.clone());
            rows.insert(target.clone(), root_value.clone());
            if let Some(ref mut p) = pending {
                p.insert(target);
            }
        }
        Tier3Action::DeleteRoot {
            partition: PartitionId::Root { group, root_id },
        } => {
            if unit != &UnitId::AccountRoots {
                return;
            }
            let target = (group.clone(), root_id.clone());
            rows.remove(&target);
            if let Some(ref mut p) = pending {
                p.insert(target);
            }
        }
        _ => {}
    }
}

fn scoped_collection_name(unit: &UnitId, collection: &str) -> String {
    format!("{}::{collection}", unit.canonical_key())
}

fn unit_cut_key(unit: &UnitId) -> String {
    format!("{REC_T3_UNIT_CUT_PREFIX}{}", unit.canonical_key())
}

fn readership_key(p: &PartitionId) -> String {
    format!("{REC_T3_READERSHIP_PREFIX}{}", p.canonical_key())
}

fn transfer_key(unit: &UnitId) -> String {
    format!("{REC_T3_TRANSFER_PREFIX}{}", unit.canonical_key())
}

fn staged_key(unit: &UnitId) -> String {
    format!("{REC_T3_STAGED_PREFIX}{}", unit.canonical_key())
}

fn read_json_set<T: for<'de> Deserialize<'de> + Ord>(
    snap: &impl Snapshot,
    key: &str,
) -> Result<BTreeSet<T>, Tier3DriverError> {
    match snap.get_driver_record(key)? {
        Some(bytes) => {
            Ok(serde_json::from_slice(&bytes).map_err(|e| PortError::Corrupt(e.to_string()))?)
        }
        None => Ok(BTreeSet::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port::MemoryPort;
    use snapback6_wire::tier3_wire::{DirectoryDelta, RowDelta, Tier3SyncResponse, UnitDelta};

    #[test]
    fn ephemeral_mode_suppresses_durability_backpressure_and_refusals_block_act_only() {
        let port = MemoryPort::new();
        let limits = Tier3DriverLimits {
            max_decided_durability: 1,
            max_kept_refusals: 1,
            ..Default::default()
        };
        let mut drv =
            Tier3SyncDriver::open_or_init(port, limits, 1, [1u8; 16], "alice", 1, 1).unwrap();
        let acct_unit = UnitId::PartitionEager(PartitionId::Account("alice".into()));

        // Action #1 accepted in `Ephemeral` mode with `durable_position = 0`!
        let n1 = drv
            .act(
                Tier3Action::RowWrite {
                    partition: PartitionId::Account("alice".into()),
                    collection: "notes".into(),
                    key: "k1".into(),
                    value: Some(b"v1".to_vec()),
                },
                [1; 8],
            )
            .unwrap();
        let req1 = drv.prepare_request().unwrap();
        let c1 = next_chain(&req1.chain, &[1; 8], &req1.actions[0].action.encode_binary());
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [1u8; 16],
                base: 0,
                position: 1,
                durable_position: 0,
                durability_mode: DurabilityModeFlag::Ephemeral,
                frontier: n1,
                chain: c1,
                attached_version: 1,
                attached_digest: req1.attached_digest,
                outcomes: vec![Tier3Outcome {
                    number: n1,
                    accepted: true,
                    reason: 0,
                    app_reason: 0,
                    position: 1,
                    chain: c1,
                    written_units: vec![acct_unit.clone()],
                    server_stamps: Vec::new(),
                    resolved_writes: Vec::new(),
                }],
                directory_deltas: Vec::new(),
                detached_partitions: Vec::new(),
                unit_deltas: vec![UnitDelta {
                    unit: acct_unit.clone(),
                    cut: 1,
                    rows: vec![RowDelta {
                        collection: "notes".into(),
                        key: "k1".into(),
                        value: Some(b"v1".to_vec()),
                    }],
                }],
                staged_pages: Vec::new(),
                deferred_units: Vec::new(),
            }),
            None,
        )
        .unwrap();

        // Ephemeral mode: decided record pruned immediately because cut caught up AND ephemeral
        // NEVER triggers DurabilityBackpressure!
        assert!(drv.decided_actions().unwrap().is_empty());
        let n2 = drv
            .act(
                Tier3Action::RowWrite {
                    partition: PartitionId::Account("alice".into()),
                    collection: "notes".into(),
                    key: "k2".into(),
                    value: Some(b"v2".to_vec()),
                },
                [2; 8],
            )
            .unwrap();
        assert_eq!(n2, 2);

        // Now deliver a refusal -> kept_refusals == max_kept_refusals (1) -> blocks `act()` ONLY!
        let req2 = drv.prepare_request().unwrap();
        let c2 = next_chain(&req2.chain, &[2; 8], &req2.actions[0].action.encode_binary());
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [1u8; 16],
                base: 1,
                position: 2,
                durable_position: 0,
                durability_mode: DurabilityModeFlag::Ephemeral,
                frontier: n2,
                chain: c2,
                attached_version: 1,
                attached_digest: req2.attached_digest,
                outcomes: vec![Tier3Outcome {
                    number: n2,
                    accepted: false,
                    reason: reason::FORBIDDEN,
                    app_reason: 0,
                    position: 2,
                    chain: c2,
                    written_units: Vec::new(),
                    server_stamps: Vec::new(),
                    resolved_writes: Vec::new(),
                }],
                directory_deltas: Vec::new(),
                detached_partitions: Vec::new(),
                unit_deltas: Vec::new(),
                staged_pages: Vec::new(),
                deferred_units: Vec::new(),
            }),
            None,
        )
        .unwrap();
        assert_eq!(
            drv.act(
                Tier3Action::RowWrite {
                    partition: PartitionId::Account("alice".into()),
                    collection: "notes".into(),
                    key: "k3".into(),
                    value: Some(b"v3".to_vec()),
                },
                [3; 8],
            ),
            Err(Tier3DriverError::KeptRefusalsCapExceeded)
        );
        // Reads & sync MUST still succeed while kept refusals cap is hit (`LLP 5000.006 §5.3`)!
        assert!(drv.prepare_request().is_ok());
        assert_eq!(
            drv.read_unit(&acct_unit, &["notes"], 100).unwrap().rows.len(),
            1
        );
    }

    #[test]
    fn non_destructive_clock_expiry_reverses_on_clock_step_back_and_family_retired_converts_pending()
    {
        let port = MemoryPort::new();
        let mut drv = Tier3SyncDriver::open_or_init(
            port,
            Tier3DriverLimits::default(),
            1,
            [2u8; 16],
            "bob",
            1,
            1,
        )
        .unwrap();
        let chat = PartitionId::Root {
            group: "chats".into(),
            root_id: "c1".into(),
        };
        let chat_u = UnitId::PartitionEager(chat.clone());
        let req = drv.prepare_request().unwrap();
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [2u8; 16],
                base: 0,
                position: 5,
                durable_position: 5,
                durability_mode: DurabilityModeFlag::SyncArchive,
                frontier: 0,
                chain: req.chain,
                attached_version: 1,
                attached_digest: req.attached_digest,
                outcomes: Vec::new(),
                directory_deltas: vec![DirectoryDelta {
                    dir_pos: 5,
                    partition: chat.clone(),
                    parent_partition: None,
                    attached: true,
                    role: Some(Role::Member),
                    expires_at: Some(5_000),
                    order_key: 5,
                    initial_units: vec![chat_u.clone()],
                }],
                detached_partitions: Vec::new(),
                unit_deltas: Vec::new(),
                staged_pages: vec![StagedPage {
                    unit: chat_u.clone(),
                    target_cut: 5,
                    page_index: 0,
                    total_pages: 1,
                    rows: vec![("msgs".into(), "m1".into(), b"hi".to_vec())],
                    tombstones: Vec::new(),
                    next_cursor: None,
                    restart_required: false,
                    publish: true,
                }],
                deferred_units: Vec::new(),
            }),
            None,
        )
        .unwrap();

        // At now_ms = 5_000 (expired) -> NotAttached, 0 rows.
        assert_eq!(
            drv.read_unit(&chat_u, &["msgs"], 5_000).unwrap().coverage,
            UnitCoverage::NotAttached
        );
        // NTP clock steps back to 4_999 -> rows STILL intact because expiry is non-destructive!
        let v = drv.read_unit(&chat_u, &["msgs"], 4_999).unwrap();
        assert_eq!(v.coverage, UnitCoverage::Held);
        assert_eq!(v.rows.get(&("msgs".into(), "m1".into())), Some(&b"hi".to_vec()));

        // FAMILY_RETIRED converts undecided actions into kept refusals with reason::FAMILY_RETIRED!
        drv.act(
            Tier3Action::RowWrite {
                partition: chat,
                collection: "msgs".into(),
                key: "m2".into(),
                value: Some(b"offline".to_vec()),
            },
            [9; 8],
        )
        .unwrap();
        let out = drv
            .install_reply(
                Tier3SyncReply::Refused(Tier3Refusal::FamilyRetired {
                    min_schema_family: 2,
                }),
                None,
            )
            .unwrap();
        assert!(matches!(
            out,
            Tier3InstallOutcome::Terminal(TerminalState::FamilyRetired {
                min_schema_family: 2
            })
        ));
        assert!(drv.pending_actions().unwrap().is_empty());
        let refusals = drv.kept_refusals().unwrap();
        assert_eq!(refusals.len(), 1);
        assert_eq!(refusals[0].reason, reason::FAMILY_RETIRED);
    }

    #[test]
    fn chain_equality_restore_preserves_pre_d_and_records_changed_verdict_durably() {
        let port = MemoryPort::new();
        let mut drv = Tier3SyncDriver::open_or_init(
            port,
            Tier3DriverLimits::default(),
            1,
            [3u8; 16],
            "alice",
            1,
            1,
        )
        .unwrap();
        let acct = PartitionId::Account("alice".into());
        let acct_u = UnitId::PartitionEager(acct.clone());

        let n1 = drv
            .act(
                Tier3Action::RowWrite {
                    partition: acct.clone(),
                    collection: "notes".into(),
                    key: "k1".into(),
                    value: Some(b"durable".to_vec()),
                },
                [1; 8],
            )
            .unwrap();
        let n2 = drv
            .act(
                Tier3Action::RowWrite {
                    partition: acct,
                    collection: "notes".into(),
                    key: "k2".into(),
                    value: Some(b"lost".to_vec()),
                },
                [2; 8],
            )
            .unwrap();
        let req1 = drv.prepare_request().unwrap();
        let c1 = next_chain(&req1.chain, &[1; 8], &req1.actions[0].action.encode_binary());
        let c2 = next_chain(&c1, &[2; 8], &req1.actions[1].action.encode_binary());
        // Both decided at pos 1 & 2, ONLY pos 1 reached durable_position `D = 1`!
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [3u8; 16],
                base: 0,
                position: 2,
                durable_position: 1,
                durability_mode: DurabilityModeFlag::AsyncArchive,
                frontier: 2,
                chain: c2,
                attached_version: 1,
                attached_digest: req1.attached_digest,
                outcomes: vec![
                    Tier3Outcome {
                        number: n1,
                        accepted: true,
                        reason: 0,
                        app_reason: 0,
                        position: 1,
                        chain: c1,
                        written_units: vec![acct_u.clone()],
                        server_stamps: Vec::new(),
                        resolved_writes: Vec::new(),
                    },
                    Tier3Outcome {
                        number: n2,
                        accepted: true,
                        reason: 0,
                        app_reason: 0,
                        position: 2,
                        chain: c2,
                        written_units: vec![acct_u.clone()],
                        server_stamps: Vec::new(),
                        resolved_writes: Vec::new(),
                    },
                ],
                directory_deltas: Vec::new(),
                detached_partitions: Vec::new(),
                unit_deltas: Vec::new(),
                staged_pages: Vec::new(),
                deferred_units: Vec::new(),
            }),
            None,
        )
        .unwrap();

        // Server crashes & restores to D=1 (frontier=1, chain=c1) under incarnation=2!
        let rest = drv
            .install_reply(
                Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
                    server_incarnation: 2,
                    restored_frontier: 1,
                    restored_chain: c1,
                    preserved_verdicts: Vec::new(),
                }),
                None,
            )
            .unwrap();
        assert_eq!(
            rest,
            Tier3InstallOutcome::ServerRestored {
                new_incarnation: 2,
                preserved_frontier: 1,
                requeued_post_d: 1,
            }
        );

        // Next request replays ONLY #2 (never renumbering #1!) and suppose #2 is now refused ->
        // driver MUST persist a durable `sb6/changed_verdicts/` record!
        let req2 = drv.prepare_request().unwrap();
        assert_eq!(req2.first_number, 2);
        assert_eq!(req2.actions.len(), 1);
        let out2 = drv
            .install_reply(
                Tier3SyncReply::Ok(Tier3SyncResponse {
                    incarnation: 2,
                    installation: [3u8; 16],
                    base: 0,
                    position: 2,
                    durable_position: 2,
                    durability_mode: DurabilityModeFlag::SyncArchive,
                    frontier: 2,
                    chain: c2,
                    attached_version: 1,
                    attached_digest: req2.attached_digest,
                    outcomes: vec![Tier3Outcome {
                        number: 2,
                        accepted: false,
                        reason: reason::FORBIDDEN,
                        app_reason: 0,
                        position: 2,
                        chain: c2,
                        written_units: Vec::new(),
                        server_stamps: Vec::new(),
                        resolved_writes: Vec::new(),
                    }],
                    directory_deltas: Vec::new(),
                    detached_partitions: Vec::new(),
                    unit_deltas: Vec::new(),
                    staged_pages: Vec::new(),
                    deferred_units: Vec::new(),
                }),
                None,
            )
            .unwrap();
        assert!(matches!(
            out2,
            Tier3InstallOutcome::Applied {
                changed_verdicts: 1,
                ..
            }
        ));
        let cvs = drv.changed_verdicts().unwrap();
        assert_eq!(cvs.len(), 1);
        assert_eq!(cvs[0].number, 2);
        assert!(cvs[0].prior_accepted);
        assert!(!cvs[0].new_accepted);
    }

    #[test]
    fn phase_a_power_cut_hides_revoked_partition_before_c_advances_and_recovers_cleanly() {
        let mut drv = Tier3SyncDriver::open_or_init(
            MemoryPort::new(),
            Tier3DriverLimits::default(),
            1,
            [7u8; 16],
            "bob",
            1,
            1,
        )
        .unwrap();
        let chat = PartitionId::Root {
            group: "chats".into(),
            root_id: "c_secret".into(),
        };
        let chat_u = UnitId::PartitionEager(chat.clone());
        let req0 = drv.prepare_request().unwrap();
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [7u8; 16],
                base: 0,
                position: 5,
                durable_position: 5,
                durability_mode: DurabilityModeFlag::SyncArchive,
                frontier: 0,
                chain: req0.chain,
                attached_version: 1,
                attached_digest: req0.attached_digest,
                outcomes: Vec::new(),
                directory_deltas: Vec::new(),
                detached_partitions: Vec::new(),
                unit_deltas: Vec::new(),
                staged_pages: vec![
                    StagedPage {
                        unit: UnitId::AccountRoots,
                        target_cut: 5,
                        page_index: 0,
                        total_pages: 1,
                        rows: vec![("chats".into(), "c_secret".into(), b"Secret".to_vec())],
                        tombstones: Vec::new(),
                        next_cursor: None,
                        restart_required: false,
                        publish: true,
                    },
                    StagedPage {
                        unit: chat_u.clone(),
                        target_cut: 5,
                        page_index: 0,
                        total_pages: 1,
                        rows: vec![("msgs".into(), "m1".into(), b"classified".to_vec())],
                        tombstones: Vec::new(),
                        next_cursor: None,
                        restart_required: false,
                        publish: true,
                    },
                ],
                deferred_units: Vec::new(),
            }),
            None,
        )
        .unwrap();
        assert_eq!(drv.read_unit(&chat_u, &["msgs"], 100).unwrap().rows.len(), 1);

        // Inject a power cut RIGHT AFTER Phase-A detach (commit N+1 succeeds, commit N+2 Phase-B fails!).
        let mut port = drv.into_port();
        let commits_before = port.commits;
        port.fail_commit_on = Some(commits_before + 2);
        let mut drv = Tier3SyncDriver::open_or_init(
            port,
            Tier3DriverLimits::default(),
            1,
            [7u8; 16],
            "bob",
            1,
            1,
        )
        .unwrap();

        let detach_reply = Tier3SyncReply::Ok(Tier3SyncResponse {
            incarnation: 1,
            installation: [7u8; 16],
            base: 5,
            position: 6,
            durable_position: 6,
            durability_mode: DurabilityModeFlag::SyncArchive,
            frontier: 0,
            chain: drv.head().frontier_chain,
            attached_version: 2,
            attached_digest: drv.head().attached_digest,
            outcomes: Vec::new(),
            directory_deltas: Vec::new(),
            detached_partitions: vec![chat],
            unit_deltas: Vec::new(),
            staged_pages: Vec::new(),
            deferred_units: Vec::new(),
        });
        assert!(matches!(
            drv.install_reply(detach_reply.clone(), None),
            Err(Tier3DriverError::Port(PortError::FaultInjected(_)))
        ));

        // Reopen after crash: Phase-A ALREADY hid `c_secret` and removed it from `AccountRoots`,
        // while `head.cut` is STILL 5 (`SourceState::Keep`!)!
        let port_after_crash = drv.into_port();
        let mut reopened = Tier3SyncDriver::open_or_init(
            port_after_crash,
            Tier3DriverLimits::default(),
            1,
            [7u8; 16],
            "bob",
            1,
            1,
        )
        .unwrap();
        assert_eq!(reopened.head().cut, 5);
        assert_eq!(
            reopened.read_unit(&chat_u, &["msgs"], 100).unwrap().coverage,
            UnitCoverage::NotAttached
        );
        assert!(
            !reopened
                .read_unit(&UnitId::AccountRoots, &["chats"], 100)
                .unwrap()
                .rows
                .contains_key(&("chats".into(), "c_secret".into()))
        );

        // Replaying the exact same reply now completes Phase-B cleanly to cut = 6!
        reopened.install_reply(detach_reply, None).unwrap();
        assert_eq!(reopened.head().cut, 6);
    }

    #[test]
    fn local_overlay_folds_row_op_join_and_create_delete_root() {
        use snapback6_wire::row::{FieldValue, JoinKind};

        let mut drv = Tier3SyncDriver::open_or_init(
            MemoryPort::new(),
            Tier3DriverLimits::default(),
            1,
            [8u8; 16],
            "alice",
            1,
            1,
        )
        .unwrap();
        let acct = PartitionId::Account("alice".into());
        let acct_u = UnitId::PartitionEager(acct.clone());

        // Attach AccountRoots at cut 0 so CreateRoot/DeleteRoot overlay is immediately visible!
        let req0 = drv.prepare_request().unwrap();
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [8u8; 16],
                base: 0,
                position: 0,
                durable_position: 0,
                durability_mode: DurabilityModeFlag::Ephemeral,
                frontier: 0,
                chain: req0.chain,
                attached_version: 1,
                attached_digest: req0.attached_digest,
                outcomes: Vec::new(),
                directory_deltas: Vec::new(),
                detached_partitions: Vec::new(),
                unit_deltas: Vec::new(),
                staged_pages: vec![StagedPage {
                    unit: UnitId::AccountRoots,
                    target_cut: 0,
                    page_index: 0,
                    total_pages: 1,
                    rows: Vec::new(),
                    tombstones: Vec::new(),
                    next_cursor: None,
                    restart_required: false,
                    publish: true,
                }],
                deferred_units: Vec::new(),
            }),
            None,
        )
        .unwrap();

        // 1. RowOp PutIfAbsent + Join(Max) folded locally!
        let mut r = Row::new();
        r.set(1, FieldValue::Int(42));
        let op1 = Operation::PutIfAbsent {
            collection: "scores".into(),
            key: "lvl1".into(),
            row: r,
        };
        let op2 = Operation::Join {
            collection: "scores".into(),
            key: "lvl1".into(),
            joins: vec![(1, JoinKind::Max, FieldValue::Int(99))],
        };
        drv.act(
            Tier3Action::RowOp {
                partition: acct.clone(),
                op_bytes: op1.encode(),
            },
            [1; 8],
        )
        .unwrap();
        drv.act(
            Tier3Action::RowOp {
                partition: acct,
                op_bytes: op2.encode(),
            },
            [2; 8],
        )
        .unwrap();
        let v = drv.read_unit(&acct_u, &["scores"], 100).unwrap();
        let raw = v.rows.get(&("scores".into(), "lvl1".into())).unwrap();
        assert_eq!(Row::decode(raw).unwrap().get(1), Some(&FieldValue::Int(99)));
        assert!(v.pending_keys.contains(&("scores".into(), "lvl1".into())));

        // 2. CreateRoot overlays onto AccountRoots immediately!
        drv.act(
            Tier3Action::CreateRoot {
                group: "chats".into(),
                root_id: "c_local".into(),
                parent_partition: None,
                root_value: b"Draft Room".to_vec(),
            },
            [3; 8],
        )
        .unwrap();
        let rv = drv
            .read_unit(&UnitId::AccountRoots, &["chats"], 100)
            .unwrap();
        assert_eq!(
            rv.rows.get(&("chats".into(), "c_local".into())),
            Some(&b"Draft Room".to_vec())
        );
    }

    #[test]
    fn closed_form_cqrs_p6_behind_collection_scoped_notheld_and_layer1_resolved_writes() {
        use snapback6_wire::row::FieldValue;
        use snapback6_wire::rules::{
            CallerPolicy, ClosedFormOp, OpInstr, OpType, OpValue,
        };

        let mut drv = Tier3SyncDriver::open_or_init(
            MemoryPort::new(),
            Tier3DriverLimits::default(),
            1,
            [9u8; 16],
            "alice",
            1,
            1,
        )
        .unwrap();

        let acct = PartitionId::Account("alice".into());
        let acct_u = UnitId::PartitionEager(acct.clone());
        let room = PartitionId::Root {
            group: "rooms".into(),
            root_id: "r1".into(),
        };
        let room_u = UnitId::PartitionEager(room.clone());

        // Op 1: editMessage(key, new_body) — checks author(1) == actor, sets body(2) = new_body.
        let op_edit_msg = ClosedFormOp {
            op_id: 1,
            name: "editMessage".into(),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![OpType::Text, OpType::Text],
            writes_collections: vec!["messages".into()],
            code: vec![
                OpInstr::PushParam(0),
                OpInstr::BindRow {
                    slot: 0,
                    partition_idx: 0,
                    collection: "messages".into(),
                },
                OpInstr::RequireRow {
                    slot: 0,
                    app_code: 101,
                },
                OpInstr::ReadField {
                    slot: 0,
                    field_number: 1,
                    ty: OpType::Text,
                },
                OpInstr::PushActor,
                OpInstr::Eq,
                OpInstr::Require { app_code: 102 },
                OpInstr::PushParam(1),
                OpInstr::WriteSet {
                    slot: 0,
                    field_numbers: vec![2],
                },
            ],
        };

        // Op 2: sendInRoom(key, body) — checks !room_root.locked(1), inserts fresh message.
        // Reads `AccountRoots` (which we intentionally leave unattached to prove NotHeld!).
        let op_send_room = ClosedFormOp {
            op_id: 2,
            name: "sendInRoom".into(),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![OpType::Text, OpType::Text],
            writes_collections: vec!["messages".into()],
            code: vec![
                OpInstr::BindRoot {
                    slot: 0,
                    partition_idx: 0,
                },
                OpInstr::RequireRow {
                    slot: 0,
                    app_code: 201,
                },
                OpInstr::ReadField {
                    slot: 0,
                    field_number: 1,
                    ty: OpType::Bool,
                },
                OpInstr::Not,
                OpInstr::Require { app_code: 202 },
                OpInstr::PushParam(0),
                OpInstr::BindFreshRow {
                    slot: 1,
                    partition_idx: 0,
                    collection: "messages".into(),
                },
                OpInstr::RequireAbsent {
                    slot: 1,
                    app_code: 203,
                },
                OpInstr::PushActor,
                OpInstr::PushParam(1),
                OpInstr::WritePut {
                    slot: 1,
                    field_numbers: vec![1, 2],
                },
            ],
        };

        // Op 3: acceptTimedQuote(quote_key) — checks expires_at(1) > now_ms, sets status(2) = "accepted".
        let op_accept_quote = ClosedFormOp {
            op_id: 3,
            name: "acceptQuote".into(),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![OpType::Text],
            writes_collections: vec!["quotes".into()],
            code: vec![
                OpInstr::PushParam(0),
                OpInstr::BindRow {
                    slot: 0,
                    partition_idx: 0,
                    collection: "quotes".into(),
                },
                OpInstr::RequireRow {
                    slot: 0,
                    app_code: 301,
                },
                OpInstr::ReadField {
                    slot: 0,
                    field_number: 1,
                    ty: OpType::Int,
                },
                OpInstr::PushNowMs,
                OpInstr::Gt,
                OpInstr::Require { app_code: 302 },
                OpInstr::PushLit(OpValue::Text("accepted".into())),
                OpInstr::WriteSet {
                    slot: 0,
                    field_numbers: vec![2],
                },
            ],
        };

        // Op 4: writeNote(key, text) — writes into `notes` collection inside `Account(alice)`.
        let op_write_note = ClosedFormOp {
            op_id: 4,
            name: "writeNote".into(),
            partition_count: 1,
            caller_policy: CallerPolicy::Readers,
            params: vec![OpType::Text, OpType::Text],
            writes_collections: vec!["notes".into()],
            code: vec![
                OpInstr::PushParam(0),
                OpInstr::BindFreshRow {
                    slot: 0,
                    partition_idx: 0,
                    collection: "notes".into(),
                },
                OpInstr::PushParam(1),
                OpInstr::WritePut {
                    slot: 0,
                    field_numbers: vec![1],
                },
            ],
        };

        drv.set_closed_form_ops(BTreeMap::from([
            (1, op_edit_msg),
            (2, op_send_room),
            (3, op_accept_quote),
            (4, op_write_note),
        ]));

        // Seed `Account(alice)` at cut=2 with quote q1 (expires_at=500) AND message m1 (author=alice),
        // and attach `room_u` at cut=2 (leaving `AccountRoots` UNATTACHED!), while global head.cut = 5
        // so `acct_u` and `room_u` are both `Behind` (`P6` test)!
        let mut m1 = Row::new();
        m1.set(1, FieldValue::Text("alice".into()));
        m1.set(2, FieldValue::Text("hello".into()));
        let mut q1 = Row::new();
        q1.set(1, FieldValue::Int(500));
        q1.set(2, FieldValue::Text("open".into()));

        let req0 = drv.prepare_request().unwrap();
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [9u8; 16],
                base: 0,
                position: 5,
                durable_position: 5,
                durability_mode: DurabilityModeFlag::SyncArchive,
                frontier: 0,
                chain: req0.chain,
                attached_version: 1,
                attached_digest: req0.attached_digest,
                outcomes: Vec::new(),
                directory_deltas: vec![DirectoryDelta {
                    dir_pos: 2,
                    partition: room.clone(),
                    parent_partition: None,
                    attached: true,
                    role: Some(Role::Owner),
                    expires_at: None,
                    order_key: 2,
                    initial_units: vec![room_u.clone()],
                }],
                detached_partitions: Vec::new(),
                unit_deltas: vec![UnitDelta {
                    unit: acct_u.clone(),
                    cut: 2, // Intentionally BEHIND head.cut=5!
                    rows: vec![
                        RowDelta {
                            collection: "messages".into(),
                            key: "m1".into(),
                            value: Some(m1.encode()),
                        },
                        RowDelta {
                            collection: "quotes".into(),
                            key: "q1".into(),
                            value: Some(q1.encode()),
                        },
                    ],
                }],
                staged_pages: vec![StagedPage {
                    unit: room_u.clone(),
                    target_cut: 2, // Behind head.cut=5!
                    page_index: 0,
                    total_pages: 1,
                    rows: Vec::new(),
                    tombstones: Vec::new(),
                    next_cursor: None,
                    restart_required: false,
                    publish: true,
                }],
                deferred_units: vec![acct_u.clone(), room_u.clone()],
            }),
            None,
        )
        .unwrap();

        // 1. P6 Behind-unit evaluation: `acct_u` is `Behind` (cut=2 < 5), NOT `NotHeld`!
        // Enqueue editMessage("m1", "edited") -> MUST project optimistically right now!
        let _n1 = drv
            .act(
                Tier3Action::CallOp {
                    partitions: vec![acct.clone()],
                    op_id: 1,
                    args: vec![
                        OpValue::Text("m1".into()),
                        OpValue::Text("edited".into()),
                    ],
                },
                [1; 8],
            )
            .unwrap();
        let v_behind = drv.read_unit(&acct_u, &["messages"], 100).unwrap();
        assert_eq!(v_behind.coverage, UnitCoverage::Behind);
        let m1_after =
            Row::decode(v_behind.rows.get(&("messages".into(), "m1".into())).unwrap()).unwrap();
        assert_eq!(m1_after.get(2), Some(&FieldValue::Text("edited".into())));
        assert!(v_behind.pending_keys.contains(&("messages".into(), "m1".into())));

        // 2. Collection-scoped NotHeld barrier:
        // - Action #2 (`sendInRoom` on `room` reading unattached `AccountRoots`) returns `NotHeld`
        //   and blocks ONLY `(room, "messages")`!
        // - Action #3 (`writeNote` on `acct` `"notes"`) MUST STILL project optimistically!
        // - Action #4 (`RowWrite` to `(room, "messages")` AFTER `NotHeld`) MUST be blocked!
        let _n2 = drv
            .act(
                Tier3Action::CallOp {
                    partitions: vec![room.clone()],
                    op_id: 2,
                    args: vec![
                        OpValue::Text("m_new".into()),
                        OpValue::Text("hi".into()),
                    ],
                },
                [2; 8],
            )
            .unwrap();
        let _n3 = drv
            .act(
                Tier3Action::CallOp {
                    partitions: vec![acct.clone()],
                    op_id: 4,
                    args: vec![
                        OpValue::Text("n1".into()),
                        OpValue::Text("unrelated note stays optimistic!".into()),
                    ],
                },
                [3; 8],
            )
            .unwrap();
        let _n4 = drv
            .act(
                Tier3Action::RowWrite {
                    partition: room.clone(),
                    collection: "messages".into(),
                    key: "m_after_barrier".into(),
                    value: Some(b"blocked".to_vec()),
                },
                [4; 8],
            )
            .unwrap();

        let v_acct_notes = drv.read_unit(&acct_u, &["notes"], 100).unwrap();
        let n1_row =
            Row::decode(v_acct_notes.rows.get(&("notes".into(), "n1".into())).unwrap()).unwrap();
        assert_eq!(
            n1_row.get(1),
            Some(&FieldValue::Text("unrelated note stays optimistic!".into()))
        );
        let v_room = drv.read_unit(&room_u, &["messages"], 100).unwrap();
        assert!(
            v_room.rows.is_empty(),
            "NotHeld sendInRoom AND subsequent causal write to (room, messages) must both pause"
        );

        // 3. Layer-1 `AcceptedBehind` CallOp pins verbatim `resolved_writes` even AFTER clock deadline passes!
        // Submit `acceptQuote("q1")` (which passed at server time 400 < 500), receive `Accepted` at
        // position 6 with `resolved_writes`, while `acct_u` stays Behind at cut=2 (`deferred_units`).
        let n5 = drv
            .act(
                Tier3Action::CallOp {
                    partitions: vec![acct.clone()],
                    op_id: 3,
                    args: vec![OpValue::Text("q1".into())],
                },
                [5; 8],
            )
            .unwrap();
        let req = drv.prepare_request().unwrap();
        let mut chain = req.chain;
        let mut outcomes = Vec::new();
        let mut q1_accepted = Row::new();
        q1_accepted.set(1, FieldValue::Int(500));
        q1_accepted.set(2, FieldValue::Text("accepted".into()));
        for (i, sub) in req.actions.iter().enumerate() {
            let num = req.first_number + i as u64;
            chain = next_chain(&chain, &sub.salt, &sub.action.encode_binary());
            let is_quote = num == n5;
            outcomes.push(Tier3Outcome {
                number: num,
                accepted: is_quote,
                reason: if is_quote { 0 } else { reason::RULE_REFUSED },
                app_reason: if is_quote { 0 } else { 202 },
                position: 6,
                chain,
                written_units: if is_quote { vec![acct_u.clone()] } else { Vec::new() },
                server_stamps: Vec::new(),
                resolved_writes: if is_quote {
                    vec![ResolvedRowWrite {
                        partition: acct.clone(),
                        collection: "quotes".into(),
                        key: "q1".into(),
                        value: Some(q1_accepted.encode()),
                    }]
                } else {
                    Vec::new()
                },
            });
        }
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [9u8; 16],
                base: 5,
                position: 6,
                durable_position: 6,
                durability_mode: DurabilityModeFlag::SyncArchive,
                frontier: n5,
                chain,
                attached_version: 2,
                attached_digest: req.attached_digest,
                outcomes,
                directory_deltas: Vec::new(),
                detached_partitions: Vec::new(),
                unit_deltas: Vec::new(),
                staged_pages: Vec::new(),
                deferred_units: vec![acct_u.clone(), room_u.clone()],
            }),
            None,
        )
        .unwrap();

        // Now read `acct_u` at `now_ms = 9999` (WELL PAST `expires_at = 500`!):
        // Layer-1 MUST pin `resolved_writes` verbatim -> `status == "accepted"` AND `pending == false`!
        let v_late = drv.read_unit(&acct_u, &["quotes"], 9_999).unwrap();
        assert_eq!(v_late.coverage, UnitCoverage::Behind);
        let q1_final =
            Row::decode(v_late.rows.get(&("quotes".into(), "q1".into())).unwrap()).unwrap();
        assert_eq!(q1_final.get(2), Some(&FieldValue::Text("accepted".into())));
        assert!(
            !v_late.pending_keys.contains(&("quotes".into(), "q1".into())),
            "Layer-1 accepted CallOp must have pending = false (P6)"
        );
        // Kept refusal captured permanent `app_reason = 202`!
        assert!(drv.kept_refusals().unwrap().iter().any(|r| r.app_reason == 202));
    }
}
