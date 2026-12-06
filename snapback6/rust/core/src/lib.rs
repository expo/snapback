//! Sans-I/O Snapback 6 sync driver (`SyncDriver<P: Port>`), convergent
//! `Unattached` local staging, paced `adopt_local`, journal-safe `SignOutMode`,
//! durable-`D` retention + backpressure, and terminal refusal handling.

// @ref LLP 5000.002#d1-peer-adapter-crate-stack-and-separate-online-client — sans-I/O driver core over narrow Port trait
#![forbid(unsafe_code)]

pub mod port;
pub mod tier3_driver;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use snapback6_schema::{Convergence, Schema};
use snapback6_wire::row::{FieldValue, JoinKind, Operation, Row};
use snapback6_wire::{
    Chain, ClientVersion, Digest32, Installation, Limits, ResponseKind, Salt, SubmittedAction,
    SyncReply, SyncRequest, SyncResponse, UpdateRequiredInfo, Verdict, WireRefusal, genesis_chain,
    next_chain, sha256,
};

use crate::port::{Batch, Port, PortError, Snapshot};

const REC_HEAD: &str = "sb6/head";
const REC_PENDING_PREFIX: &str = "sb6/pending/";
const REC_DECIDED_PREFIX: &str = "sb6/decided/";
const REC_REFUSED_PREFIX: &str = "sb6/refused/";
const REC_ADOPT_CURSOR: &str = "sb6/adopt_cursor";
const REC_UNATTACHED_META: &str = "sb6/unattached_meta";

/// Sign-out policy: `Isolate` is the safe default (LLP 1209.000 D1);
/// `KeepLocalCopy` exports only schema-declared `convergent` personal collections.
// @ref LLP 5000.003#d1-convergent-personal-collection-adoption-and-keep-local-detach-amending-llp-5000-5--llp-5000000 — Isolate default vs convergent KeepLocalCopy
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignOutMode {
    Isolate,
    KeepLocalCopy { discard_unsettled_non_convergent: bool },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalState {
    AccountDeleted,
    UpdateRequired(UpdateRequiredInfo),
    FamilyRetired { min_schema_family: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAction {
    pub number: u64,
    pub salt: Salt,
    pub op_bytes: Vec<u8>,
    pub chain: Chain,
}

/// Retained decided action kept until the server's contiguous durable position `D`
/// passes `decision_position` (LLP 5000.000 P13, LLP 5000.005 D1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecidedAction {
    pub number: u64,
    pub salt: Salt,
    pub op_bytes: Vec<u8>,
    pub chain: Chain,
    pub decision_position: u64,
    pub accepted: bool,
    pub refusal_reason: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptRefusal {
    pub number: u64,
    pub reason: u8,
    pub op_bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedVerdictReport {
    pub number: u64,
    pub prior_accepted: bool,
    pub new_accepted: bool,
    pub op_bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverHead {
    pub incarnation: u64,
    pub installation: Installation,
    pub account_id: String,
    pub cut: u64,
    pub durable_position: u64,
    pub frontier: u64,
    pub acknowledged: u64,
    pub last_saved: u64,
    pub frontier_chain: Chain,
    pub last_chain: Chain,
    pub terminal: Option<TerminalState>,
}

/// Provenance metadata recorded on an `Unattached` local convergent store.
// @ref LLP 5000.003#d1-convergent-personal-collection-adoption-and-keep-local-detach-amending-llp-5000-5--llp-5000000 — source_account_digest prevents cross-account leakage
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnattachedMeta {
    pub source_account_digest: Option<Digest32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptionCursor {
    pub last_collection: String,
    pub last_key: String,
    pub adopted_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverError {
    Port(PortError),
    BacklogFull,
    /// Client reached its decided-record retention cap while server `D` stalled (LLP 5000.005 D1).
    DurabilityBackpressure,
    Terminal(TerminalState),
    NotConvergentPersonal(String),
    CrossAccountAdoptionRequiresConfirmation,
    UnsettledNonConvergentObligations {
        pending_non_convergent: usize,
        kept_refusals: usize,
        unarchived_decided: usize,
    },
    SchemaRejected(u8),
    InvalidReply(&'static str),
}

impl From<PortError> for DriverError {
    fn from(e: PortError) -> Self {
        Self::Port(e)
    }
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DriverError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    NothingNew,
    Applied {
        cut: u64,
        durable_position: u64,
        trimmed_decided: usize,
    },
    /// Server restored under a new incarnation; decided actions above restored frontier re-queued.
    ServerRestored {
        new_incarnation: u64,
        requeued_actions: usize,
    },
    Terminal(TerminalState),
}

pub fn account_digest(app_salt: &str, account_id: &str) -> Digest32 {
    let mut input = Vec::with_capacity(app_salt.len() + 1 + account_id.len());
    input.extend_from_slice(app_salt.as_bytes());
    input.push(b':');
    input.extend_from_slice(account_id.as_bytes());
    sha256(&input)
}

/// Deterministic sans-I/O unattached local store for offline-first personal play
/// before any sign-in (only schema-declared `convergent` personal collections admitted).
pub struct UnattachedStore<P: Port> {
    port: P,
    schema: Schema,
}

impl<P: Port> UnattachedStore<P> {
    pub fn open(mut port: P, schema: Schema, source_account_digest: Option<Digest32>) -> Result<Self, DriverError> {
        let has_meta = port.snapshot()?.get_driver_record(REC_UNATTACHED_META)?.is_some();
        if !has_meta {
            let meta = UnattachedMeta { source_account_digest };
            port.commit(Batch {
                driver_records: vec![(
                    REC_UNATTACHED_META.into(),
                    Some(serde_json::to_vec(&meta).unwrap()),
                )],
                ..Default::default()
            })?;
        }
        Ok(Self { port, schema })
    }

    pub fn into_port(self) -> P {
        self.port
    }

    pub fn provenance(&self) -> Result<Option<Digest32>, DriverError> {
        let snap = self.port.snapshot()?;
        let Some(bytes) = snap.get_driver_record(REC_UNATTACHED_META)? else {
            return Ok(None);
        };
        let meta: UnattachedMeta =
            serde_json::from_slice(&bytes).map_err(|e| PortError::Corrupt(e.to_string()))?;
        Ok(meta.source_account_digest)
    }

    /// Record an offline write into a declared `convergent` personal collection.
    pub fn write(&mut self, op: &Operation) -> Result<bool, DriverError> {
        if !self.schema.is_convergent_personal(op.collection()) {
            return Err(DriverError::NotConvergentPersonal(
                op.collection().to_owned(),
            ));
        }
        self.schema
            .admit_operation(op, false)
            .map_err(DriverError::SchemaRejected)?;

        let mut row = match self.port.snapshot()?.get_row(op.collection(), op.key())? {
            Some(bytes) => Some(Row::decode(&bytes).map_err(|_| PortError::Corrupt("row".into()))?),
            None => None,
        };
        let changed = op.apply(&mut row).map_err(DriverError::SchemaRejected)?;
        if changed {
            self.port.commit(Batch {
                row_writes: vec![(
                    op.collection().to_owned(),
                    op.key().to_owned(),
                    row.map(|r| r.encode()),
                )],
                ..Default::default()
            })?;
        }
        Ok(changed)
    }

    pub fn read_collection(&self, collection: &str) -> Result<BTreeMap<String, Row>, DriverError> {
        let raw = self.port.snapshot()?.scan_collection(collection)?;
        let mut out = BTreeMap::new();
        for (k, v) in raw {
            let row = Row::decode(&v).map_err(|_| PortError::Corrupt("row".into()))?;
            out.insert(k, row);
        }
        Ok(out)
    }

    /// Collect all convergent rows in deterministic `(collection, key)` order for paced adoption.
    pub fn export_convergent_entries(&self) -> Result<Vec<(String, String, Row)>, DriverError> {
        let snap = self.port.snapshot()?;
        let mut items = Vec::new();
        for group in self.schema.groups.values() {
            for (cname, coll) in &group.collections {
                if coll.convergence != Convergence::None {
                    for (k, v) in snap.scan_collection(cname)? {
                        let row = Row::decode(&v).map_err(|_| PortError::Corrupt("row".into()))?;
                        items.push((cname.clone(), k, row));
                    }
                }
            }
        }
        Ok(items)
    }
}

/// Sans-I/O sync driver over any peer `Port` adapter.
pub struct SyncDriver<P: Port> {
    port: P,
    schema: Schema,
    limits: Limits,
    version: ClientVersion,
    head: DriverHead,
}

impl<P: Port> SyncDriver<P> {
    pub fn open_or_init(
        mut port: P,
        schema: Schema,
        limits: Limits,
        version: ClientVersion,
        incarnation: u64,
        installation: Installation,
        account_id: String,
    ) -> Result<Self, DriverError> {
        let existing = port.snapshot()?.get_driver_record(REC_HEAD)?;
        let head = match existing {
            Some(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| PortError::Corrupt(e.to_string()))?
            }
            None => {
                let genesis = genesis_chain(&installation, incarnation);
                let head = DriverHead {
                    incarnation,
                    installation,
                    account_id,
                    cut: 0,
                    durable_position: 0,
                    frontier: 0,
                    acknowledged: 0,
                    last_saved: 0,
                    frontier_chain: genesis,
                    last_chain: genesis,
                    terminal: None,
                };
                port.commit(Batch {
                    driver_records: vec![(REC_HEAD.into(), Some(serde_json::to_vec(&head).unwrap()))],
                    ..Default::default()
                })?;
                head
            }
        };
        Ok(Self {
            port,
            schema,
            limits,
            version,
            head,
        })
    }

    pub fn head(&self) -> &DriverHead {
        &self.head
    }

    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    pub fn port(&self) -> &P {
        &self.port
    }

    pub fn into_port(self) -> P {
        self.port
    }

    /// Upgrade the executable's `ClientVersion` after an app update without mutating
    /// queued outbox bytes (LLP 5000.005 D2). Clears `UpdateRequired` so a compatible
    /// build can resume syncing preserved offline actions.
    pub fn upgrade_client_version(&mut self, new_version: ClientVersion) -> Result<(), DriverError> {
        self.version = new_version;
        if matches!(self.head.terminal, Some(TerminalState::UpdateRequired(_))) {
            self.head.terminal = None;
            self.port.commit(Batch {
                driver_records: vec![(
                    REC_HEAD.into(),
                    Some(serde_json::to_vec(&self.head).unwrap()),
                )],
                ..Default::default()
            })?;
        }
        Ok(())
    }

    pub fn pending_actions(&self) -> Result<Vec<PendingAction>, DriverError> {
        let map = self.port.snapshot()?.list_driver_records(REC_PENDING_PREFIX)?;
        let mut out = Vec::with_capacity(map.len());
        for bytes in map.values() {
            let p: PendingAction =
                serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?;
            out.push(p);
        }
        out.sort_by_key(|p| p.number);
        Ok(out)
    }

    pub fn decided_actions(&self) -> Result<Vec<DecidedAction>, DriverError> {
        let map = self.port.snapshot()?.list_driver_records(REC_DECIDED_PREFIX)?;
        let mut out = Vec::with_capacity(map.len());
        for bytes in map.values() {
            let d: DecidedAction =
                serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?;
            out.push(d);
        }
        out.sort_by_key(|d| d.number);
        Ok(out)
    }

    pub fn kept_refusals(&self) -> Result<Vec<KeptRefusal>, DriverError> {
        let map = self.port.snapshot()?.list_driver_records(REC_REFUSED_PREFIX)?;
        let mut out = Vec::with_capacity(map.len());
        for bytes in map.values() {
            let r: KeptRefusal =
                serde_json::from_slice(bytes).map_err(|e| PortError::Corrupt(e.to_string()))?;
            out.push(r);
        }
        out.sort_by_key(|r| r.number);
        Ok(out)
    }

    /// Save a new action locally in one strict atomic batch before sending.
    /// Enforces both the pending backlog bound (`limits.run`) and decided-record
    /// retention backpressure (`limits.decided_cap`, LLP 5000.005 D1).
    // @ref LLP 5000.005#d1-unified-off-machine-archive--live-snapshots-compliance-barriers-and-p9p11-amendments-amending-llp-5000-102--llp-5000000 — decided-record retention backpressure
    pub fn act(&mut self, op: &Operation, salt: Salt) -> Result<u64, DriverError> {
        if let Some(ref term) = self.head.terminal {
            return Err(DriverError::Terminal(term.clone()));
        }
        self.schema
            .admit_operation(op, false)
            .map_err(DriverError::SchemaRejected)?;

        let pending_count = self.pending_actions()?.len();
        if pending_count >= self.limits.run as usize {
            return Err(DriverError::BacklogFull);
        }
        let decided_count = self.decided_actions()?.len();
        if decided_count >= self.limits.decided_cap as usize {
            return Err(DriverError::DurabilityBackpressure);
        }

        let number = self.head.last_saved + 1;
        let op_bytes = op.encode();
        let chain = next_chain(&self.head.last_chain, &salt, &op_bytes);

        let mut next_head = self.head.clone();
        next_head.last_saved = number;
        next_head.last_chain = chain;

        let record = PendingAction {
            number,
            salt,
            op_bytes,
            chain,
        };
        self.port.commit(Batch {
            driver_records: vec![
                (
                    format!("{REC_PENDING_PREFIX}{number:020}"),
                    Some(serde_json::to_vec(&record).unwrap()),
                ),
                (REC_HEAD.into(), Some(serde_json::to_vec(&next_head).unwrap())),
            ],
            ..Default::default()
        })?;
        self.head = next_head;
        Ok(number)
    }

    /// Compute the optimistic view of a collection (LLP 5000.000 P6): confirmed
    /// rows from one pinned snapshot with pending actions folded in number order.
    pub fn view_collection(
        &self,
        collection: &str,
    ) -> Result<BTreeMap<String, (Row, bool)>, DriverError> {
        let snap = self.port.snapshot()?;
        let confirmed_raw = snap.scan_collection(collection)?;
        let mut confirmed = BTreeMap::new();
        for (k, v) in confirmed_raw {
            confirmed.insert(
                k,
                Row::decode(&v).map_err(|_| PortError::Corrupt("row".into()))?,
            );
        }
        let mut current = confirmed.clone();

        let pending_map = snap.list_driver_records(REC_PENDING_PREFIX)?;
        let mut pending: Vec<PendingAction> = pending_map
            .values()
            .map(|b| serde_json::from_slice(b).map_err(|e| PortError::Corrupt(e.to_string())))
            .collect::<Result<_, _>>()?;
        pending.sort_by_key(|p| p.number);

        for p in pending {
            if let Ok(op) = Operation::decode(&p.op_bytes)
                && op.collection() == collection
            {
                let mut cell = current.get(op.key()).cloned();
                if op.apply(&mut cell).is_ok() {
                    match cell {
                        Some(r) => {
                            current.insert(op.key().to_owned(), r);
                        }
                        None => {
                            current.remove(op.key());
                        }
                    }
                }
            }
        }

        let mut view = BTreeMap::new();
        for (k, r) in current {
            let is_pending = confirmed.get(&k) != Some(&r);
            view.insert(k, (r, is_pending));
        }
        Ok(view)
    }

    /// Build the next `SyncRequest` to send over any `Exchange`.
    /// Returns `Err(Terminal)` if the installation is terminally fenced (`ACCOUNT_DELETED`,
    /// `UPDATE_REQUIRED`, or `FAMILY_RETIRED`), halting retry loops cleanly.
    pub fn prepare_request(&self) -> Result<SyncRequest, DriverError> {
        if let Some(ref term) = self.head.terminal {
            return Err(DriverError::Terminal(term.clone()));
        }
        let pending = self.pending_actions()?;
        let first_number = self.head.frontier + 1;
        let run: Vec<PendingAction> = pending
            .into_iter()
            .filter(|p| p.number >= first_number)
            .take(self.limits.run as usize)
            .collect();
        let chain = run
            .last()
            .map(|p| p.chain)
            .unwrap_or(self.head.frontier_chain);
        let actions = run
            .into_iter()
            .map(|p| SubmittedAction {
                salt: p.salt,
                op_bytes: p.op_bytes,
            })
            .collect();
        Ok(SyncRequest {
            version: self.version.clone(),
            incarnation: self.head.incarnation,
            installation: self.head.installation,
            base: self.head.cut,
            acknowledged: self.head.frontier,
            first_number,
            chain,
            actions,
        })
    }

    /// Install a `SyncReply` in one atomic batch (LLP 5000.000 P3, P11, P13).
    /// Supports atomic `D`-only advancement when `C` is unchanged (LLP 5000.005 D1).
    // @ref LLP 5000.005#d1-unified-off-machine-archive--live-snapshots-compliance-barriers-and-p9p11-amendments-amending-llp-5000-102--llp-5000000 — atomic D-only install
    pub fn install_reply(&mut self, reply: SyncReply) -> Result<InstallOutcome, DriverError> {
        match reply {
            SyncReply::Refusal(WireRefusal::AccountDeleted) => {
                let term = TerminalState::AccountDeleted;
                self.set_terminal(term.clone())?;
                Ok(InstallOutcome::Terminal(term))
            }
            SyncReply::Refusal(WireRefusal::UpdateRequired(info)) => {
                let term = TerminalState::UpdateRequired(info);
                self.set_terminal(term.clone())?;
                Ok(InstallOutcome::Terminal(term))
            }
            SyncReply::Refusal(WireRefusal::FamilyRetired { min_schema_family }) => {
                let term = TerminalState::FamilyRetired { min_schema_family };
                self.set_terminal(term.clone())?;
                Ok(InstallOutcome::Terminal(term))
            }
            SyncReply::Refusal(_) => Err(DriverError::InvalidReply("non-terminal wire refusal")),
            SyncReply::Response(resp) => self.install_response(resp),
        }
    }

    fn set_terminal(&mut self, term: TerminalState) -> Result<(), DriverError> {
        let mut next_head = self.head.clone();
        next_head.terminal = Some(term);
        self.port.commit(Batch {
            driver_records: vec![(
                REC_HEAD.into(),
                Some(serde_json::to_vec(&next_head).unwrap()),
            )],
            ..Default::default()
        })?;
        self.head = next_head;
        Ok(())
    }

    fn install_response(&mut self, resp: SyncResponse) -> Result<InstallOutcome, DriverError> {
        if resp.installation != self.head.installation {
            return Err(DriverError::InvalidReply("installation mismatch"));
        }
        if resp.incarnation != self.head.incarnation {
            return Err(DriverError::InvalidReply("incarnation mismatch; use handle_server_restore"));
        }
        if resp.base != self.head.cut {
            return Err(DriverError::InvalidReply("base mismatch"));
        }
        if resp.durable_position > resp.position || resp.position < self.head.cut {
            return Err(DriverError::InvalidReply("monotonicity violation"));
        }

        let no_cut_change = resp.position == self.head.cut;
        let no_durable_change = resp.durable_position == self.head.durable_position;
        if no_cut_change
            && no_durable_change
            && resp.images.is_empty()
            && resp.outcomes.is_empty()
            && resp.kind != ResponseKind::Whole
        {
            return Ok(InstallOutcome::NothingNew);
        }

        let pending = self.pending_actions()?;
        let pending_by_num: BTreeMap<u64, PendingAction> =
            pending.into_iter().map(|p| (p.number, p)).collect();
        let existing_decided = self.decided_actions()?;

        let mut next_head = self.head.clone();
        next_head.cut = resp.position;
        next_head.durable_position = next_head.durable_position.max(resp.durable_position);
        next_head.frontier = resp.frontier;
        next_head.acknowledged = resp.acknowledged;
        next_head.frontier_chain = resp.chain;

        let mut driver_records = Vec::new();
        for out in &resp.outcomes {
            if let Some(p) = pending_by_num.get(&out.number) {
                driver_records.push((format!("{REC_PENDING_PREFIX}{:020}", out.number), None));
                match out.verdict {
                    Verdict::Accepted { position } => {
                        if position > next_head.durable_position {
                            let rec = DecidedAction {
                                number: p.number,
                                salt: p.salt,
                                op_bytes: p.op_bytes.clone(),
                                chain: p.chain,
                                decision_position: position,
                                accepted: true,
                                refusal_reason: None,
                            };
                            driver_records.push((
                                format!("{REC_DECIDED_PREFIX}{:020}", p.number),
                                Some(serde_json::to_vec(&rec).unwrap()),
                            ));
                        }
                    }
                    Verdict::Refused { reason, position } => {
                        let kept = KeptRefusal {
                            number: p.number,
                            reason,
                            op_bytes: p.op_bytes.clone(),
                        };
                        driver_records.push((
                            format!("{REC_REFUSED_PREFIX}{:020}", p.number),
                            Some(serde_json::to_vec(&kept).unwrap()),
                        ));
                        if position > next_head.durable_position {
                            let rec = DecidedAction {
                                number: p.number,
                                salt: p.salt,
                                op_bytes: p.op_bytes.clone(),
                                chain: p.chain,
                                decision_position: position,
                                accepted: false,
                                refusal_reason: Some(reason),
                            };
                            driver_records.push((
                                format!("{REC_DECIDED_PREFIX}{:020}", p.number),
                                Some(serde_json::to_vec(&rec).unwrap()),
                            ));
                        }
                    }
                }
            }
        }

        // Trim any previously retained decided records now at or below durable_position `D`.
        let mut trimmed_decided = 0usize;
        for d in existing_decided {
            if d.decision_position <= next_head.durable_position {
                driver_records.push((format!("{REC_DECIDED_PREFIX}{:020}", d.number), None));
                trimmed_decided += 1;
            }
        }

        driver_records.push((REC_HEAD.into(), Some(serde_json::to_vec(&next_head).unwrap())));

        let row_writes = resp
            .images
            .into_iter()
            .map(|img| (img.collection, img.key, img.value))
            .collect();

        self.port.commit(Batch {
            row_writes,
            replace_all_rows: resp.kind == ResponseKind::Whole,
            driver_records,
        })?;
        self.head = next_head;

        Ok(InstallOutcome::Applied {
            cut: self.head.cut,
            durable_position: self.head.durable_position,
            trimmed_decided,
        })
    }

    /// Handle a server restore under a strictly new `new_incarnation` (LLP 5000.000 P13):
    /// resets the confirmed cut to 0 for replacement and re-queues every retained decided
    /// action above `restored_position` plus all still-pending actions in number order
    /// under fresh chain hashes for the new incarnation!
    pub fn handle_server_restore(
        &mut self,
        new_incarnation: u64,
        restored_position: u64,
    ) -> Result<InstallOutcome, DriverError> {
        if new_incarnation == 0 || new_incarnation == self.head.incarnation {
            return Err(DriverError::InvalidReply("restore must mint a new incarnation"));
        }
        let decided = self.decided_actions()?;
        let pending = self.pending_actions()?;

        let mut to_replay: Vec<(Salt, Vec<u8>)> = Vec::new();
        for d in &decided {
            if d.decision_position > restored_position {
                to_replay.push((d.salt, d.op_bytes.clone()));
            }
        }
        for p in &pending {
            to_replay.push((p.salt, p.op_bytes.clone()));
        }

        let genesis = genesis_chain(&self.head.installation, new_incarnation);
        let mut chain = genesis;
        let mut driver_records = Vec::new();
        for d in &decided {
            driver_records.push((format!("{REC_DECIDED_PREFIX}{:020}", d.number), None));
        }
        for p in &pending {
            driver_records.push((format!("{REC_PENDING_PREFIX}{:020}", p.number), None));
        }

        let requeued = to_replay.len();
        for (idx, (salt, op_bytes)) in to_replay.into_iter().enumerate() {
            let number = (idx + 1) as u64;
            chain = next_chain(&chain, &salt, &op_bytes);
            let rec = PendingAction {
                number,
                salt,
                op_bytes,
                chain,
            };
            driver_records.push((
                format!("{REC_PENDING_PREFIX}{number:020}"),
                Some(serde_json::to_vec(&rec).unwrap()),
            ));
        }

        let next_head = DriverHead {
            incarnation: new_incarnation,
            installation: self.head.installation,
            account_id: self.head.account_id.clone(),
            cut: 0,
            durable_position: 0,
            frontier: 0,
            acknowledged: 0,
            last_saved: requeued as u64,
            frontier_chain: genesis,
            last_chain: chain,
            terminal: None,
        };
        driver_records.push((REC_HEAD.into(), Some(serde_json::to_vec(&next_head).unwrap())));

        self.port.commit(Batch {
            replace_all_rows: true,
            row_writes: vec![],
            driver_records,
        })?;
        self.head = next_head;

        Ok(InstallOutcome::ServerRestored {
            new_incarnation,
            requeued_actions: requeued,
        })
    }

    /// Paced, resumable, crash-safe adoption from an `UnattachedStore` into this
    /// authenticated installation (LLP 5000.003 D1).
    ///
    /// - Refuses cross-account adoption unless `confirm_cross_account == true`.
    /// - Enqueues at most `max_chunk` rows (bounded by remaining outbox capacity)
    ///   and persists an `AdoptionCursor` atomically with each chunk so power cuts
    ///   mid-adoption resume cleanly without losing rows or duplicating non-lattice writes.
    /// - Returns `(adopted_this_step, done)`.
    // @ref LLP 5000.003#d1-convergent-personal-collection-adoption-and-keep-local-detach-amending-llp-5000-5--llp-5000000 — paced resumable convergent adoption
    pub fn adopt_unattached_step<U: Port, F: FnMut() -> Salt>(
        &mut self,
        unattached: &UnattachedStore<U>,
        app_salt: &str,
        confirm_cross_account: bool,
        max_chunk: usize,
        mut next_salt: F,
    ) -> Result<(usize, bool), DriverError> {
        if let Some(source_digest) = unattached.provenance()? {
            let current_digest = account_digest(app_salt, &self.head.account_id);
            if source_digest != current_digest && !confirm_cross_account {
                return Err(DriverError::CrossAccountAdoptionRequiresConfirmation);
            }
        }

        let cursor: Option<AdoptionCursor> = match self
            .port
            .snapshot()?
            .get_driver_record(REC_ADOPT_CURSOR)?
        {
            Some(bytes) => {
                Some(serde_json::from_slice(&bytes).map_err(|e| PortError::Corrupt(e.to_string()))?)
            }
            None => None,
        };

        let entries = unattached.export_convergent_entries()?;
        let remaining: Vec<(String, String, Row)> = entries
            .into_iter()
            .filter(|(c, k, _)| match &cursor {
                None => true,
                Some(cur) => (c.as_str(), k.as_str()) > (cur.last_collection.as_str(), cur.last_key.as_str()),
            })
            .collect();

        if remaining.is_empty() {
            if cursor.is_some() {
                self.port.commit(Batch {
                    driver_records: vec![(REC_ADOPT_CURSOR.into(), None)],
                    ..Default::default()
                })?;
            }
            return Ok((0, true));
        }

        let pending_count = self.pending_actions()?.len();
        let avail = (self.limits.run as usize).saturating_sub(pending_count);
        let take_n = avail.min(max_chunk).min(remaining.len());
        if take_n == 0 {
            return Ok((0, false));
        }

        let mut next_head = self.head.clone();
        let mut driver_records = Vec::new();
        let mut last_c = String::new();
        let mut last_k = String::new();

        for (collection, key, row) in remaining.iter().take(take_n) {
            let op = self.convergent_op_for_row(collection, key, row)?;
            self.schema
                .admit_operation(&op, false)
                .map_err(DriverError::SchemaRejected)?;
            let salt = next_salt();
            let op_bytes = op.encode();
            let number = next_head.last_saved + 1;
            let chain = next_chain(&next_head.last_chain, &salt, &op_bytes);
            next_head.last_saved = number;
            next_head.last_chain = chain;
            let rec = PendingAction {
                number,
                salt,
                op_bytes,
                chain,
            };
            driver_records.push((
                format!("{REC_PENDING_PREFIX}{number:020}"),
                Some(serde_json::to_vec(&rec).unwrap()),
            ));
            last_c.clone_from(collection);
            last_k.clone_from(key);
        }

        let done = take_n == remaining.len();
        if done {
            driver_records.push((REC_ADOPT_CURSOR.into(), None));
        } else {
            let new_cursor = AdoptionCursor {
                last_collection: last_c,
                last_key: last_k,
                adopted_count: cursor.map_or(0, |c| c.adopted_count) + take_n,
            };
            driver_records.push((
                REC_ADOPT_CURSOR.into(),
                Some(serde_json::to_vec(&new_cursor).unwrap()),
            ));
        }
        driver_records.push((REC_HEAD.into(), Some(serde_json::to_vec(&next_head).unwrap())));

        self.port.commit(Batch {
            driver_records,
            ..Default::default()
        })?;
        self.head = next_head;
        Ok((take_n, done))
    }

    fn convergent_op_for_row(
        &self,
        collection: &str,
        key: &str,
        row: &Row,
    ) -> Result<Operation, DriverError> {
        let Some((_, _, coll)) = self.schema.find_collection(collection) else {
            return Err(DriverError::NotConvergentPersonal(collection.to_owned()));
        };
        match coll.convergence {
            Convergence::KeyOnlyMark => Ok(Operation::PutIfAbsent {
                collection: collection.to_owned(),
                key: key.to_owned(),
                row: Row::new(),
            }),
            Convergence::FieldJoins => {
                let mut joins: Vec<(u32, JoinKind, FieldValue)> = Vec::new();
                for field in &coll.fields {
                    if let (Some(join), Some(val)) = (field.join, row.fields.get(&field.number)) {
                        joins.push((field.number, join, val.clone()));
                    }
                }
                Ok(Operation::Join {
                    collection: collection.to_owned(),
                    key: key.to_owned(),
                    joins,
                })
            }
            Convergence::None => Err(DriverError::NotConvergentPersonal(collection.to_owned())),
        }
    }

    /// Journal-safe detach into a fresh `UnattachedStore` (`SignOutMode::KeepLocalCopy`).
    ///
    /// Copies ONLY schema-declared `convergent` personal collections tagged with
    /// `source_account_digest`, and refuses to silently discard unsettled non-convergent
    /// obligations (`P5`, `P6`, `P13`) unless explicitly confirmed by the caller!
    // @ref LLP 5000.003#d1-convergent-personal-collection-adoption-and-keep-local-detach-amending-llp-5000-5--llp-5000000 — journal-safe KeepLocalCopy with provenance
    pub fn detach_to_local<U: Port>(
        &self,
        dest_port: U,
        app_salt: &str,
        mode: SignOutMode,
    ) -> Result<Option<UnattachedStore<U>>, DriverError> {
        match mode {
            SignOutMode::Isolate => Ok(None),
            SignOutMode::KeepLocalCopy {
                discard_unsettled_non_convergent,
            } => {
                let pending_non_convergent = self
                    .pending_actions()?
                    .into_iter()
                    .filter(|p| {
                        Operation::decode(&p.op_bytes)
                            .map(|op| !self.schema.is_convergent_personal(op.collection()))
                            .unwrap_or(true)
                    })
                    .count();
                let kept_refusals = self.kept_refusals()?.len();
                let unarchived_decided = self
                    .decided_actions()?
                    .into_iter()
                    .filter(|d| {
                        Operation::decode(&d.op_bytes)
                            .map(|op| !self.schema.is_convergent_personal(op.collection()))
                            .unwrap_or(true)
                    })
                    .count();

                if !discard_unsettled_non_convergent
                    && (pending_non_convergent > 0 || kept_refusals > 0 || unarchived_decided > 0)
                {
                    return Err(DriverError::UnsettledNonConvergentObligations {
                        pending_non_convergent,
                        kept_refusals,
                        unarchived_decided,
                    });
                }

                let digest = account_digest(app_salt, &self.head.account_id);
                let mut local =
                    UnattachedStore::open(dest_port, self.schema.clone(), Some(digest))?;

                for group in self.schema.groups.values() {
                    for (cname, coll) in &group.collections {
                        if coll.convergence != Convergence::None {
                            let view = self.view_collection(cname)?;
                            for (key, (row, _)) in view {
                                let op = self.convergent_op_for_row(cname, &key, &row)?;
                                local.write(&op)?;
                            }
                        }
                    }
                }
                Ok(Some(local))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port::MemoryPort;
    use snapback6_schema::{Audience, CollectionSpec, FieldSpec, FieldType, GroupSpec, WriteAuthority};
    use snapback6_wire::{ActionOutcome, RowImage};

    fn test_schema() -> Schema {
        Schema {
            family: 1,
            revision: 1,
            enums: BTreeMap::new(),
            groups: BTreeMap::from([(
                "progress".into(),
                GroupSpec {
                    audience: Audience::Account,
                    write_authority: WriteAuthority::Readers,
                    collections: BTreeMap::from([
                        (
                            "solved_puzzles".into(),
                            CollectionSpec {
                                convergence: Convergence::KeyOnlyMark,
                                fields: vec![],
                            },
                        ),
                        (
                            "solved_dailies".into(),
                            CollectionSpec {
                                convergence: Convergence::FieldJoins,
                                fields: vec![FieldSpec {
                                    number: 1,
                                    name: "best_solve_ms".into(),
                                    ty: FieldType::Int,
                                    join: Some(JoinKind::Min),
                                }],
                            },
                        ),
                        (
                            "notes".into(),
                            CollectionSpec {
                                convergence: Convergence::None,
                                fields: vec![FieldSpec {
                                    number: 1,
                                    name: "title".into(),
                                    ty: FieldType::Text,
                                    join: None,
                                }],
                            },
                        ),
                    ]),
                },
            )]),
            read_functions: BTreeMap::new(),
        }
    }

    #[test]
    fn paced_crash_safe_adoption_and_cross_account_guard() {
        let schema = test_schema();
        let mut local = UnattachedStore::open(MemoryPort::new(), schema.clone(), None).unwrap();
        // 150 offline solves exceeds default run limit of 64.
        for i in 0..150 {
            local
                .write(&Operation::PutIfAbsent {
                    collection: "solved_puzzles".into(),
                    key: format!("pic:{i:03}"),
                    row: Row::new(),
                })
                .unwrap();
        }
        // Non-convergent collection rejected by UnattachedStore.
        assert!(matches!(
            local.write(&Operation::Add {
                collection: "notes".into(),
                key: "n1".into(),
                row: Row::new(),
            }),
            Err(DriverError::NotConvergentPersonal(_))
        ));

        let mut port = MemoryPort::new();
        // Simulate power cut on the 2nd commit (during first adoption chunk).
        port.fail_commit_on = Some(2);
        let mut driver = SyncDriver::open_or_init(
            port,
            schema.clone(),
            Limits { run: 64, ..Limits::default() },
            ClientVersion::default(),
            1,
            [1u8; 16],
            "acct:alice".into(),
        )
        .unwrap();

        let mut salt_ctr = 0u64;
        let mut next_salt = || {
            salt_ctr += 1;
            salt_ctr.to_be_bytes()
        };

        // First chunk fails due to simulated power cut -> nothing mutated.
        assert!(driver
            .adopt_unattached_step(&local, "wiggleroom", false, 50, &mut next_salt)
            .is_err());
        assert_eq!(driver.pending_actions().unwrap().len(), 0);

        // Retry succeeds in chunk 1 (50 rows).
        let (n1, done1) = driver
            .adopt_unattached_step(&local, "wiggleroom", false, 50, &mut next_salt)
            .unwrap();
        assert_eq!((n1, done1), (50, false));

        // Simulate server accepting first 50 so outbox empties, then continue adopting remaining 100.
        let req1 = driver.prepare_request().unwrap();
        assert_eq!(req1.actions.len(), 50);
        let outcomes: Vec<ActionOutcome> = (1..=50)
            .map(|n| ActionOutcome {
                number: n,
                verdict: Verdict::Accepted { position: n },
            })
            .collect();
        let images: Vec<RowImage> = (0..50)
            .map(|i| RowImage {
                collection: "solved_puzzles".into(),
                key: format!("pic:{i:03}"),
                value: Some(Row::new().encode()),
            })
            .collect();
        driver
            .install_reply(SyncReply::Response(SyncResponse {
                kind: ResponseKind::Delta,
                incarnation: 1,
                installation: [1u8; 16],
                base: 0,
                position: 50,
                durable_position: 50,
                frontier: 50,
                acknowledged: 50,
                chain: req1.chain,
                images,
                outcomes,
            }))
            .unwrap();

        // Chunk 2 (50) & Chunk 3 (50) finish all 150 rows.
        let (n2, done2) = driver
            .adopt_unattached_step(&local, "wiggleroom", false, 50, &mut next_salt)
            .unwrap();
        assert_eq!((n2, done2), (50, false));
        // Clear pending to take final 50.
        let req2 = driver.prepare_request().unwrap();
        let outcomes2: Vec<ActionOutcome> = (51..=100)
            .map(|n| ActionOutcome {
                number: n,
                verdict: Verdict::Accepted { position: n },
            })
            .collect();
        driver
            .install_reply(SyncReply::Response(SyncResponse {
                kind: ResponseKind::Delta,
                incarnation: 1,
                installation: [1u8; 16],
                base: 50,
                position: 100,
                durable_position: 100,
                frontier: 100,
                acknowledged: 100,
                chain: req2.chain,
                images: vec![],
                outcomes: outcomes2,
            }))
            .unwrap();

        let (n3, done3) = driver
            .adopt_unattached_step(&local, "wiggleroom", false, 50, &mut next_salt)
            .unwrap();
        assert_eq!((n3, done3), (50, true));

        // Now detach Alice's convergent rows (`KeepLocalCopy`), then try adopting into Bob!
        let detached = driver
            .detach_to_local(
                MemoryPort::new(),
                "wiggleroom",
                SignOutMode::KeepLocalCopy {
                    discard_unsettled_non_convergent: false,
                },
            )
            .unwrap()
            .expect("local copy");

        let mut bob_driver = SyncDriver::open_or_init(
            MemoryPort::new(),
            schema,
            Limits::default(),
            ClientVersion::default(),
            1,
            [2u8; 16],
            "acct:bob".into(),
        )
        .unwrap();

        // Cross-account adoption refused without explicit user confirmation!
        assert!(matches!(
            bob_driver.adopt_unattached_step(&detached, "wiggleroom", false, 64, &mut next_salt),
            Err(DriverError::CrossAccountAdoptionRequiresConfirmation)
        ));
        // With explicit confirmation, allowed.
        let (adopted, _) = bob_driver
            .adopt_unattached_step(&detached, "wiggleroom", true, 64, &mut next_salt)
            .unwrap();
        assert_eq!(adopted, 64);
    }

    #[test]
    fn d_only_install_trims_decided_and_enforces_backpressure() {
        let schema = test_schema();
        let mut driver = SyncDriver::open_or_init(
            MemoryPort::new(),
            schema,
            Limits {
                run: 64,
                decided_cap: 2,
                ..Limits::default()
            },
            ClientVersion::default(),
            1,
            [3u8; 16],
            "acct:a".into(),
        )
        .unwrap();

        for i in 1..=2u8 {
            driver
                .act(
                    &Operation::PutIfAbsent {
                        collection: "solved_puzzles".into(),
                        key: format!("p{i}"),
                        row: Row::new(),
                    },
                    [i; 8],
                )
                .unwrap();
        }
        let req = driver.prepare_request().unwrap();
        // Server decides both at positions 1 and 2, but D is still 0 (lagged async archive).
        driver
            .install_reply(SyncReply::Response(SyncResponse {
                kind: ResponseKind::Delta,
                incarnation: 1,
                installation: [3u8; 16],
                base: 0,
                position: 2,
                durable_position: 0,
                frontier: 2,
                acknowledged: 2,
                chain: req.chain,
                images: vec![],
                outcomes: vec![
                    ActionOutcome { number: 1, verdict: Verdict::Accepted { position: 1 } },
                    ActionOutcome { number: 2, verdict: Verdict::Accepted { position: 2 } },
                ],
            }))
            .unwrap();
        assert_eq!(driver.decided_actions().unwrap().len(), 2);

        // Next save hits DurabilityBackpressure because decided_cap = 2 and D has not advanced!
        assert!(matches!(
            driver.act(
                &Operation::PutIfAbsent {
                    collection: "solved_puzzles".into(),
                    key: "p3".into(),
                    row: Row::new(),
                },
                [3; 8],
            ),
            Err(DriverError::DurabilityBackpressure)
        ));

        // Server sends D-only advancement reply (C unchanged at 2, D advances 0 -> 2).
        let out = driver
            .install_reply(SyncReply::Response(SyncResponse {
                kind: ResponseKind::Delta,
                incarnation: 1,
                installation: [3u8; 16],
                base: 2,
                position: 2,
                durable_position: 2,
                frontier: 2,
                acknowledged: 2,
                chain: req.chain,
                images: vec![],
                outcomes: vec![],
            }))
            .unwrap();
        assert_eq!(
            out,
            InstallOutcome::Applied {
                cut: 2,
                durable_position: 2,
                trimmed_decided: 2,
            }
        );
        assert_eq!(driver.decided_actions().unwrap().len(), 0);
        // Saves immediately succeed again!
        assert!(driver
            .act(
                &Operation::PutIfAbsent {
                    collection: "solved_puzzles".into(),
                    key: "p3".into(),
                    row: Row::new(),
                },
                [4; 8],
            )
            .is_ok());
    }

    #[test]
    fn keep_local_copy_refuses_silently_wiping_unsettled_non_convergent_journal() {
        let schema = test_schema();
        let mut driver = SyncDriver::open_or_init(
            MemoryPort::new(),
            schema,
            Limits::default(),
            ClientVersion::default(),
            1,
            [4u8; 16],
            "acct:a".into(),
        )
        .unwrap();
        driver
            .act(
                &Operation::Add {
                    collection: "notes".into(),
                    key: "draft1".into(),
                    row: Row::new(),
                },
                [1; 8],
            )
            .unwrap();
        assert!(matches!(
            driver.detach_to_local(
                MemoryPort::new(),
                "app",
                SignOutMode::KeepLocalCopy {
                    discard_unsettled_non_convergent: false,
                },
            ),
            Err(DriverError::UnsettledNonConvergentObligations {
                pending_non_convergent: 1,
                ..
            })
        ));
    }
}
