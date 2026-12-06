//! Tier-3 device model, world-visible conformance oracle (`LLP 5000` §8.3–§8.5,
//! `LLP 5000.000` P1–P15, `LLP 5000.006`, `LLP 5000.007 D1–D3`), disclosure
//! non-interference checks (`LLP 5000` §8.4), seeded wrong-version negative controls,
//! and `LLP 5000` §9 speed budget tests.
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000#83-the-oracle-and-what-it-may-not-read — world-visible oracle verifying P1–P15 and §8.4 disclosure
// @ref LLP 5000.006#22-finite-stateless-keyset-transfers--append-only-sealed-segments — tests finite keyset transfer liveness under continuous writes
// @ref LLP 5000.006#5-settled-resolutions-of-llp-5000000-7 — verifies chain-equality restore reconciliation without renumbering
use std::collections::{BTreeMap, BTreeSet};

use snapback6_wire::{Chain, Digest32, Installation, Salt, genesis_chain, next_chain};

use crate::reference::ReferenceTier3Server;
use crate::types::{
    DEFAULT_MAX_REPLY_BYTES, DurabilityModeFlag, PartitionId, StagedPage, Tier3Action,
    Tier3Outcome, Tier3Refusal, Tier3SubmittedAction, Tier3SyncReply, Tier3SyncRequest,
    TransferCursor, UnitId, attached_units_digest,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    Held,
    Behind,
    NotAttached,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitView {
    pub coverage: Coverage,
    pub rows: BTreeMap<(String, String), Vec<u8>>,
    pub pending_keys: BTreeSet<(String, String)>,
}

type RowMap = BTreeMap<(String, String), Vec<u8>>;

#[derive(Clone, Debug)]
struct HeldUnit {
    cut: u64,
    rows: RowMap,
}

#[derive(Clone, Debug)]
struct DecidedRecordEntry {
    action: Tier3SubmittedAction,
    outcome: Tier3Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedOutcomeReport {
    pub original_number: u64,
    pub old_accepted: bool,
    pub new_accepted: bool,
    pub action: Tier3Action,
}

/// Device-side Tier-3 driver model honoring `LLP 5000.000` P1–P15 and `LLP 5000.006`.
#[derive(Clone, Debug)]
pub struct Tier3DeviceClient {
    pub account_id: String,
    pub incarnation: u64,
    pub installation: Installation,
    pub schema_family: u32,
    pub schema_revision: u32,
    pub l: u64,
    pub f: u64,
    pub c: u64,
    pub d: u64,
    pub durability_mode: DurabilityModeFlag,
    /// Chain at `f` (i.e. before submitting `first_number = f + 1`).
    pub frontier_chain: Chain,
    /// Tip chain at `l`.
    pub chain: Chain,
    /// Historical chains by action number for chain-equality restore reconciliation (`LLP 5000.006 §5.5`).
    chain_by_number: BTreeMap<u64, Chain>,
    /// Server-acknowledged attached-set version (`LLP 5000.007 D1.2`).
    pub attached_version: u64,
    pub attached_digest: Digest32,
    need_resync_attached: bool,
    undecided: BTreeMap<u64, Tier3SubmittedAction>,
    decided: BTreeMap<u64, DecidedRecordEntry>,
    held: BTreeMap<UnitId, HeldUnit>,
    staged: BTreeMap<UnitId, (u64, RowMap)>,
    transfers: BTreeMap<UnitId, TransferCursor>,
    want_attach: BTreeSet<UnitId>,
    want_release: BTreeSet<UnitId>,
    deferred_units: BTreeSet<UnitId>,
    readership_expires_at: BTreeMap<PartitionId, Option<i64>>,
    pub max_reply_bytes: u32,
    pub restored_reports: usize,
    pub copied_store_reports: usize,
    pub changed_outcome_reports: Vec<ChangedOutcomeReport>,
    /// Seeded fault flag (for negative-control verification of P6 only).
    pub seed_p6_double_lay: bool,
}

impl Tier3DeviceClient {
    pub fn new(account_id: impl Into<String>, incarnation: u64, installation: Installation) -> Self {
        let acct = account_id.into();
        let mut held = BTreeMap::new();
        held.insert(
            UnitId::PartitionEager(PartitionId::Account(acct.clone())),
            HeldUnit {
                cut: 0,
                rows: BTreeMap::new(),
            },
        );
        let genesis = genesis_chain(&installation, incarnation);
        let held_vec: Vec<UnitId> = held.keys().cloned().collect();
        let digest = attached_units_digest(&held_vec);
        Self {
            account_id: acct,
            incarnation,
            installation,
            schema_family: 1,
            schema_revision: 1,
            l: 0,
            f: 0,
            c: 0,
            d: 0,
            durability_mode: DurabilityModeFlag::AsyncArchive,
            frontier_chain: genesis,
            chain: genesis,
            chain_by_number: BTreeMap::from([(0, genesis)]),
            attached_version: 0,
            attached_digest: digest,
            need_resync_attached: true,
            undecided: BTreeMap::new(),
            decided: BTreeMap::new(),
            held,
            staged: BTreeMap::new(),
            transfers: BTreeMap::new(),
            want_attach: BTreeSet::new(),
            want_release: BTreeSet::new(),
            deferred_units: BTreeSet::new(),
            readership_expires_at: BTreeMap::new(),
            max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
            restored_reports: 0,
            copied_store_reports: 0,
            changed_outcome_reports: Vec::new(),
            seed_p6_double_lay: false,
        }
    }

    pub fn act(&mut self, action: Tier3Action, salt: Salt) -> u64 {
        let num = self.l + 1;
        let op_bytes = action.encode_binary();
        self.chain = next_chain(&self.chain, &salt, &op_bytes);
        self.chain_by_number.insert(num, self.chain);
        self.l = num;
        self.undecided
            .insert(num, Tier3SubmittedAction { salt, action });
        num
    }

    pub fn attach(&mut self, unit: UnitId) {
        self.want_release.remove(&unit);
        self.want_attach.insert(unit);
    }

    pub fn release(&mut self, unit: UnitId) {
        self.want_attach.remove(&unit);
        self.staged.remove(&unit);
        self.transfers.remove(&unit);
        self.held.remove(&unit);
        self.want_release.insert(unit);
        let held_vec: Vec<UnitId> = self.held.keys().cloned().collect();
        self.attached_digest = attached_units_digest(&held_vec);
    }

    pub fn held_units(&self) -> Vec<UnitId> {
        self.held.keys().cloned().collect()
    }

    pub fn has_staged(&self, unit: &UnitId) -> bool {
        self.staged.contains_key(unit) || self.transfers.contains_key(unit)
    }

    pub fn unit_cut(&self, unit: &UnitId) -> Option<u64> {
        self.held.get(unit).map(|h| h.cut)
    }

    /// `LLP 5000.000` P6 + P12 + P15 read of one unit at explicit local `now_ms`.
    pub fn read_unit(&self, unit: &UnitId, now_ms: i64) -> UnitView {
        // P12 local expiry check with ZERO network exchange!
        if let Some(p) = unit.partition()
            && let Some(Some(exp)) = self.readership_expires_at.get(p)
            && now_ms >= *exp
        {
            return UnitView {
                coverage: Coverage::NotAttached,
                rows: BTreeMap::new(),
                pending_keys: BTreeSet::new(),
            };
        }
        let Some(h) = self.held.get(unit) else {
            // Staged-but-unpublished unit is NEVER readable (`P3`, `P15`).
            return UnitView {
                coverage: Coverage::NotAttached,
                rows: BTreeMap::new(),
                pending_keys: BTreeSet::new(),
            };
        };
        let coverage = if h.cut == self.c {
            Coverage::Held
        } else {
            Coverage::Behind
        };
        let mut rows = h.rows.clone();
        let mut pending_keys = BTreeSet::new();

        // P6: lay accepted decided actions ONLY onto units whose cut < action.decision_pos
        // (unless seeded fault `seed_p6_double_lay` intentionally violates P6!).
        for entry in self.decided.values() {
            if !entry.outcome.accepted {
                continue;
            }
            if h.cut < entry.outcome.position || self.seed_p6_double_lay {
                apply_local_overlay(unit, &entry.action.action, &mut rows, None);
            }
        }
        // Lay undecided actions in number order and mark changed rows pending.
        for sub in self.undecided.values() {
            apply_local_overlay(unit, &sub.action, &mut rows, Some(&mut pending_keys));
        }

        // P12 non-destructive read-time expiry filter for AccountRoots rows (`LLP 5000.006 §3.2`).
        if unit == &UnitId::AccountRoots {
            rows.retain(|(group, root_id), _| {
                let pid = PartitionId::Root {
                    group: group.clone(),
                    root_id: root_id.clone(),
                };
                !matches!(self.readership_expires_at.get(&pid), Some(Some(exp)) if now_ms >= *exp)
            });
        }

        UnitView {
            coverage,
            rows,
            pending_keys,
        }
    }

    pub fn prepare_request(&self, page_rows_limit: usize) -> Tier3SyncRequest {
        let first_number = self.f + 1;
        let actions: Vec<Tier3SubmittedAction> = self
            .undecided
            .range(first_number..)
            .map(|(_, a)| a.clone())
            .collect();
        let held_vec: Vec<UnitId> = self.held.keys().cloned().collect();
        let digest = attached_units_digest(&held_vec);
        let behind_units: Vec<(UnitId, u64)> = self
            .held
            .iter()
            .filter(|(_, h)| h.cut < self.c)
            .map(|(u, h)| (u.clone(), h.cut))
            .collect();
        let attached_units = if self.need_resync_attached || self.attached_version == 0 {
            held_vec
        } else {
            Vec::new()
        };
        Tier3SyncRequest {
            incarnation: self.incarnation,
            installation: self.installation,
            schema_family: self.schema_family,
            schema_revision: self.schema_revision,
            base: self.c,
            first_number,
            chain: self.frontier_chain,
            attached_version: self.attached_version,
            attached_digest: digest,
            behind_units,
            attached_units,
            want_attach: self.want_attach.iter().cloned().collect(),
            want_release: self.want_release.iter().cloned().collect(),
            transfers: self.transfers.values().cloned().collect(),
            max_reply_bytes: self.max_reply_bytes,
            page_rows_limit: page_rows_limit.max(1) as u32,
            actions,
        }
    }

    /// Install a server reply atomically (`P3`, `P8`, `P11`, `P12`, `P13`, `P14`, `P15`).
    pub fn install_reply(
        &mut self,
        reply: &Tier3SyncReply,
        new_installation_if_copied: Option<Installation>,
    ) -> Result<(), String> {
        match reply {
            Tier3SyncReply::Refused(Tier3Refusal::AttachedResyncRequired { .. }) => {
                self.need_resync_attached = true;
                self.attached_version = 0;
                Ok(())
            }
            Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
                server_incarnation,
                restored_frontier,
                restored_chain,
                preserved_verdicts,
            }) => {
                // P13 + LLP 5000.006 §5.5: server restored under a strictly new incarnation!
                if *server_incarnation == self.incarnation {
                    return Err(
                        "P13 violation: WrongIncarnation carried identical incarnation".into(),
                    );
                }
                self.restored_reports += 1;

                // Chain-equality reconciliation (`LLP 5000.006 §5.5`):
                // If the server preserved `restored_frontier > 0`, verify that OUR chain at
                // `restored_frontier` matches `restored_chain`!
                if *restored_frontier > 0 {
                    let local_chain_match = self
                        .chain_by_number
                        .get(restored_frontier)
                        .is_some_and(|c| c == restored_chain);
                    if !local_chain_match {
                        // Divergent chain after restore -> P14 copied-store fork!
                        let new_inst = new_installation_if_copied.ok_or(
                            "P14: restore chain divergence requires fresh installation id",
                        )?;
                        self.copied_store_reports += 1;
                        let replay_undecided: Vec<Tier3SubmittedAction> =
                            self.undecided.values().cloned().collect();
                        self.incarnation = *server_incarnation;
                        self.installation = new_inst;
                        self.c = 0;
                        self.d = 0;
                        self.f = 0;
                        self.l = 0;
                        let genesis = genesis_chain(&new_inst, self.incarnation);
                        self.frontier_chain = genesis;
                        self.chain = genesis;
                        self.chain_by_number = BTreeMap::from([(0, genesis)]);
                        self.undecided.clear();
                        self.decided.clear();
                        self.staged.clear();
                        self.transfers.clear();
                        self.attached_version = 0;
                        self.need_resync_attached = true;
                        for h in self.held.values_mut() {
                            h.cut = 0;
                            h.rows.clear();
                        }
                        for (i, mut sub) in replay_undecided.into_iter().enumerate() {
                            sub.salt[0] ^= 0x5A;
                            sub.salt[7] = sub.salt[7].wrapping_add((i as u8) + 1);
                            self.act(sub.action, sub.salt);
                        }
                        return Ok(());
                    }

                    // Matching chain! Preserve verdicts `<= restored_frontier` without renumbering!
                    for pv in preserved_verdicts {
                        if let Some(sub) = self.undecided.remove(&pv.number) {
                            self.decided.insert(
                                pv.number,
                                DecidedRecordEntry {
                                    action: sub,
                                    outcome: pv.clone(),
                                },
                            );
                        }
                    }
                    // Anything decided strictly above `restored_frontier` was lost in the crash:
                    // move it back to undecided keeping the EXACT same action numbers & salts!
                    let lost_nums: Vec<u64> = self
                        .decided
                        .range((restored_frontier + 1)..)
                        .map(|(&n, _)| n)
                        .collect();
                    for n in lost_nums {
                        if let Some(entry) = self.decided.remove(&n) {
                            self.undecided.insert(n, entry.action);
                        }
                    }

                    self.incarnation = *server_incarnation;
                    self.f = *restored_frontier;
                    self.frontier_chain = *restored_chain;
                    self.c = 0;
                    self.d = 0;
                    self.staged.clear();
                    self.transfers.clear();
                    self.attached_version = 0;
                    self.need_resync_attached = true;
                    for h in self.held.values_mut() {
                        h.cut = 0;
                        h.rows.clear();
                    }
                    // Rebuild `chain` & `chain_by_number` from `restored_frontier` onward.
                    self.chain = self.frontier_chain;
                    self.chain_by_number.retain(|&n, _| n <= *restored_frontier);
                    let tail_nums: Vec<u64> = self.undecided.keys().copied().collect();
                    for n in tail_nums {
                        let sub = &self.undecided[&n];
                        self.chain = next_chain(&self.chain, &sub.salt, &sub.action.encode_binary());
                        self.chain_by_number.insert(n, self.chain);
                        self.l = self.l.max(n);
                    }
                    return Ok(());
                }

                // `restored_frontier == 0`: full clean replay under the new incarnation.
                let replay_decided: Vec<(u64, DecidedRecordEntry)> = self
                    .decided
                    .iter()
                    .map(|(&n, e)| (n, e.clone()))
                    .collect();
                let replay_undecided: Vec<Tier3SubmittedAction> =
                    self.undecided.values().cloned().collect();

                self.incarnation = *server_incarnation;
                self.c = 0;
                self.d = 0;
                self.f = 0;
                self.l = 0;
                let genesis = genesis_chain(&self.installation, self.incarnation);
                self.frontier_chain = genesis;
                self.chain = genesis;
                self.chain_by_number = BTreeMap::from([(0, genesis)]);
                self.undecided.clear();
                self.decided.clear();
                self.staged.clear();
                self.transfers.clear();
                self.attached_version = 0;
                self.need_resync_attached = true;
                for h in self.held.values_mut() {
                    h.cut = 0;
                    h.rows.clear();
                }
                for (_, entry) in replay_decided {
                    self.act(entry.action.action, entry.action.salt);
                }
                for sub in replay_undecided {
                    self.act(sub.action, sub.salt);
                }
                Ok(())
            }
            Tier3SyncReply::Refused(Tier3Refusal::CopiedStore {
                matched_verdicts, ..
            }) => {
                // P14: copied store detected! Accept matched verdicts, re-save remaining
                // undecided actions under a fresh installation with fresh salts.
                self.copied_store_reports += 1;
                let matched_nums: BTreeSet<u64> =
                    matched_verdicts.iter().map(|v| v.number).collect();
                let remaining: Vec<Tier3SubmittedAction> = self
                    .undecided
                    .iter()
                    .filter(|(n, _)| !matched_nums.contains(n))
                    .map(|(_, a)| a.clone())
                    .collect();
                let new_inst = new_installation_if_copied
                    .ok_or("copied store requires a fresh installation id")?;
                self.installation = new_inst;
                self.c = 0;
                self.d = 0;
                self.f = 0;
                self.l = 0;
                let genesis = genesis_chain(&new_inst, self.incarnation);
                self.frontier_chain = genesis;
                self.chain = genesis;
                self.chain_by_number = BTreeMap::from([(0, genesis)]);
                self.undecided.clear();
                self.decided.clear();
                self.staged.clear();
                self.transfers.clear();
                self.attached_version = 0;
                self.need_resync_attached = true;
                for (i, mut sub) in remaining.into_iter().enumerate() {
                    // Fresh salt so the new installation never aliases the sibling copy!
                    sub.salt[0] ^= 0xA5;
                    sub.salt[7] = sub.salt[7].wrapping_add((i as u8) + 1);
                    self.act(sub.action, sub.salt);
                }
                Ok(())
            }
            Tier3SyncReply::Refused(other) => Err(format!("sync refused: {other:?}")),
            Tier3SyncReply::Ok(resp) => {
                // P11 / P8 header validation before mutating anything!
                if resp.incarnation != self.incarnation {
                    return Err("P11: mismatched incarnation in Ok reply".into());
                }
                if resp.base != self.c {
                    return Err(format!("P11: base {} != local C {}", resp.base, self.c));
                }
                if resp.position < self.c
                    || resp.durable_position < self.d
                    || resp.frontier < self.f
                {
                    return Err("P8: monotonic cursor regressed".into());
                }
                if resp.durable_position > resp.position {
                    return Err("P8: D > C".into());
                }

                // Atomic in-memory staging before committing to `self` (`P3`, `P11`).
                let mut next = self.clone();
                next.c = resp.position;
                next.d = resp.durable_position;
                next.durability_mode = resp.durability_mode;
                next.f = resp.frontier;
                next.frontier_chain = resp.chain;
                next.attached_version = resp.attached_version;
                next.attached_digest = resp.attached_digest;
                next.need_resync_attached = false;
                next.want_release.clear();

                // Record verdicts & update historical chain table.
                for out in &resp.outcomes {
                    next.chain_by_number.insert(out.number, out.chain);
                    if let Some(sub) = next.undecided.remove(&out.number) {
                        next.decided.insert(
                            out.number,
                            DecidedRecordEntry {
                                action: sub,
                                outcome: out.clone(),
                            },
                        );
                    }
                }

                // Apply directory deltas (record expires_at for local P12 enforcement!).
                for dd in &resp.directory_deltas {
                    if dd.attached {
                        next.readership_expires_at
                            .insert(dd.partition.clone(), dd.expires_at);
                    } else {
                        next.readership_expires_at.remove(&dd.partition);
                        next.held.retain(|u, _| u.partition() != Some(&dd.partition));
                        next.staged.retain(|u, _| u.partition() != Some(&dd.partition));
                        next.transfers.retain(|u, _| u.partition() != Some(&dd.partition));
                        next.want_attach.retain(|u| u.partition() != Some(&dd.partition));
                    }
                }

                // P12: drop any detached partition in the exact same atomic batch!
                for p in &resp.detached_partitions {
                    next.readership_expires_at.remove(p);
                    next.held.retain(|u, _| u.partition() != Some(p));
                    next.staged.retain(|u, _| u.partition() != Some(p));
                    next.transfers.retain(|u, _| u.partition() != Some(p));
                    next.want_attach.retain(|u| u.partition() != Some(p));
                }

                // Apply unit deltas.
                for ud in &resp.unit_deltas {
                    if let Some(h) = next.held.get_mut(&ud.unit) {
                        if ud.cut < h.cut {
                            return Err("P8: unit cut regressed".into());
                        }
                        h.cut = ud.cut;
                        for rd in &ud.rows {
                            match &rd.value {
                                Some(v) => {
                                    h.rows.insert(
                                        (rd.collection.clone(), rd.key.clone()),
                                        v.clone(),
                                    );
                                }
                                None => {
                                    h.rows.remove(&(rd.collection.clone(), rd.key.clone()));
                                }
                            }
                        }
                    }
                }
                // Advance cut of unchanged (non-deferred!) still-attached units to `C`!
                let delta_units: BTreeSet<&UnitId> =
                    resp.unit_deltas.iter().map(|u| &u.unit).collect();
                let deferred_set: BTreeSet<&UnitId> = resp.deferred_units.iter().collect();
                next.deferred_units = resp.deferred_units.iter().cloned().collect();
                for (u, h) in &mut next.held {
                    if !delta_units.contains(u) && !deferred_set.contains(u) {
                        h.cut = resp.position;
                    }
                }

                // P15: apply bounded staged pages; publish ONLY when `page.publish == true`!
                for page in &resp.staged_pages {
                    apply_staged_page(&mut next, page);
                }

                // Dual-pin pruning: keep decided records until BOTH `position <= D` (unless
                // ephemeral) AND every held unit has caught up (`min_cut >= position`).
                let min_cut = next.held.values().map(|h| h.cut).min().unwrap_or(next.c);
                next.decided.retain(|_, e| {
                    let durability_pin = next.durability_mode != DurabilityModeFlag::Ephemeral
                        && e.outcome.position > next.d;
                    let cut_pin = e.outcome.position > min_cut;
                    durability_pin || cut_pin
                });

                *self = next;
                Ok(())
            }
        }
    }
}

fn apply_staged_page(client: &mut Tier3DeviceClient, page: &StagedPage) {
    if page.restart_required {
        client.staged.remove(&page.unit);
        client.transfers.remove(&page.unit);
        client.want_attach.insert(page.unit.clone());
        return;
    }
    let entry = client
        .staged
        .entry(page.unit.clone())
        .or_insert_with(|| (page.target_cut, BTreeMap::new()));
    entry.0 = page.target_cut;
    for (c, k, v) in &page.rows {
        entry.1.insert((c.clone(), k.clone()), v.clone());
    }
    for (c, k) in &page.tombstones {
        entry.1.remove(&(c.clone(), k.clone()));
    }
    if page.publish {
        let (cut, rows) = client.staged.remove(&page.unit).unwrap();
        client.transfers.remove(&page.unit);
        if cut < client.c {
            client.deferred_units.insert(page.unit.clone());
        }
        client.held.insert(page.unit.clone(), HeldUnit { cut, rows });
        client.want_attach.remove(&page.unit);
    } else if let Some(cur) = &page.next_cursor {
        client.transfers.insert(page.unit.clone(), cur.clone());
        client.want_attach.remove(&page.unit);
    }
}

fn apply_local_overlay(
    unit: &UnitId,
    action: &Tier3Action,
    rows: &mut BTreeMap<(String, String), Vec<u8>>,
    mut pending: Option<&mut BTreeSet<(String, String)>>,
) {
    if let Tier3Action::RowWrite {
        partition,
        collection,
        key,
        value,
    } = action
    {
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
}

/// World-visible oracle asserting `LLP 5000.000` P6, P7, P8, P12, P15 invariants
/// over `(server, client, now_ms)` without reading client-internal staging logs!
pub fn verify_world_promises(
    server: &ReferenceTier3Server,
    client: &Tier3DeviceClient,
    now_ms: i64,
) -> Result<(), String> {
    if client.d > client.c {
        return Err(format!("P8 violation: D={} > C={}", client.d, client.c));
    }
    if client.f > client.l {
        return Err(format!("P1/P8 violation: F={} > L={}", client.f, client.l));
    }

    for unit in client.held_units() {
        let view = client.read_unit(&unit, now_ms);
        if let Some(p) = unit.partition() {
            // P12: viewer must be authorized to read every partition whose rows it exposes!
            if !server.can_read(&client.account_id, p, now_ms)
                && view.coverage != Coverage::NotAttached
            {
                return Err(format!(
                    "P12 violation: viewer `{}` still holds readable unit {:?} after losing readership",
                    client.account_id, unit
                ));
            }
        }
        // P7: when client is caught up to server position with no undecided actions, every
        // held unit's rows MUST equal the server's rows at that exact cut!
        if client.c == server.position()
            && client.l == client.f
            && view.coverage == Coverage::Held
        {
            let expected = server.snapshot_unit_rows_for(&client.account_id, &unit, now_ms);
            if view.rows != expected {
                return Err(format!(
                    "P6/P7 violation on {:?}: client rows {:?} != server rows {:?}",
                    unit, view.rows, expected
                ));
            }
        }
        // P7 single-cut check: an attached non-deferred unit's cut MUST match `client.c`!
        if let Some(h) = client.held.get(&unit)
            && !client.deferred_units.contains(&unit)
            && h.cut != client.c
            && client.c == server.position()
        {
            return Err(format!(
                "P7 violation: attached unit {:?} cut {} != client C {}",
                unit, h.cut, client.c
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::{Tier3SqlServer, build_reply_from_wal_snapshot};
    use crate::types::{
        CanonicalTier3Wire, DEFAULT_MAX_UNIT_BYTES, LazyCollectionConfig, MaintainedRootField,
        Role, SeededFault, Tier3GroupSpec, Tier3Schema,
    };
    use rusqlite::{Connection, OpenFlags};
    use snapback6_wire::row::{FieldValue, Row};
    use std::time::Instant;

    fn chat_schema() -> Tier3Schema {
        let mut groups = BTreeMap::new();
        groups.insert(
            "chats".into(),
            Tier3GroupSpec {
                name: "chats".into(),
                by_root: true,
                through_parent: None,
                lazy_collections: BTreeMap::from([(
                    "messages".into(),
                    LazyCollectionConfig {
                        hold_newest: 1,
                        segment_capacity: 2,
                        max_unit_bytes: DEFAULT_MAX_UNIT_BYTES,
                    },
                )]),
                maintained_root_fields: vec![MaintainedRootField {
                    root_field_number: 5,
                    source_collection: "messages".into(),
                    source_field_number: 4,
                }],
            },
        );
        groups.insert(
            "threads".into(),
            Tier3GroupSpec {
                name: "threads".into(),
                by_root: true,
                through_parent: Some("chats".into()),
                lazy_collections: BTreeMap::new(),
                maintained_root_fields: Vec::new(),
            },
        );
        Tier3Schema {
            groups,
            release: None,
        }
    }

    fn sync_both(
        ref_srv: &mut ReferenceTier3Server,
        sql_srv: &mut Tier3SqlServer,
        client: &mut Tier3DeviceClient,
        now_ms: i64,
        page_limit: usize,
    ) -> Tier3SyncReply {
        let req = client.prepare_request(page_limit);
        let r1 = ref_srv.handle_sync(&client.account_id, now_ms, &req);
        let r2 = sql_srv.handle_sync(&client.account_id, now_ms, &req).unwrap();
        assert_eq!(
            r1.encode_canonical(),
            r2.encode_canonical(),
            "Reference and SQLite replies MUST be byte-for-byte identical!\nref={r1:#?}\nsql={r2:#?}"
        );
        client.install_reply(&r1, None).unwrap();
        verify_world_promises(ref_srv, client, now_ms).unwrap();
        r1
    }

    #[test]
    fn reference_and_sqlite_are_byte_identical_across_multi_partition_two_viewer_history() {
        let schema = chat_schema();
        let mut ref_srv = ReferenceTier3Server::new(schema.clone(), 1, true);
        let mut sql_srv = Tier3SqlServer::open_in_memory(schema, 1, true).unwrap();

        let alice_inst = [1u8; 16];
        let bob_inst = [2u8; 16];
        ref_srv.register_installation("alice", alice_inst);
        sql_srv.register_installation("alice", alice_inst).unwrap();
        ref_srv.register_installation("bob", bob_inst);
        sql_srv.register_installation("bob", bob_inst).unwrap();

        let mut alice = Tier3DeviceClient::new("alice", 1, alice_inst);
        let mut bob = Tier3DeviceClient::new("bob", 1, bob_inst);

        let chat_p = PartitionId::Root {
            group: "chats".into(),
            root_id: "c1".into(),
        };
        let thread_p = PartitionId::Root {
            group: "threads".into(),
            root_id: "t1".into(),
        };

        // 1. Alice creates chat root c1, child thread t1 (`through chats`), and grants Bob membership with expiry!
        alice.act(
            Tier3Action::CreateRoot {
                group: "chats".into(),
                root_id: "c1".into(),
                parent_partition: None,
                root_value: b"Room 1".to_vec(),
            },
            [1; 8],
        );
        alice.act(
            Tier3Action::CreateRoot {
                group: "threads".into(),
                root_id: "t1".into(),
                parent_partition: Some(chat_p.clone()),
                root_value: b"Thread 1".to_vec(),
            },
            [2; 8],
        );
        alice.act(
            Tier3Action::GrantMember {
                partition: chat_p.clone(),
                target_account: "bob".into(),
                role: Role::Member,
                expires_at: Some(5_000),
            },
            [3; 8],
        );
        // Last-owner guard: Alice cannot revoke herself while sole owner!
        alice.act(
            Tier3Action::RevokeMember {
                partition: chat_p.clone(),
                target_account: "alice".into(),
            },
            [4; 8],
        );
        let r = sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 1_000, 1);
        if let Tier3SyncReply::Ok(resp) = r {
            assert!(resp.outcomes[0].accepted);
            assert!(resp.outcomes[1].accepted);
            assert!(resp.outcomes[2].accepted);
            assert!(
                !resp.outcomes[3].accepted,
                "last-owner guard MUST refuse sole-owner revoke!"
            );
        }
        assert!(
            sql_srv.last_decision_statements() <= 22,
            "decision statements {} exceeded 22",
            sql_srv.last_decision_statements()
        );

        // 2. Write 3 messages into lazy `messages` (segment_capacity = 2) -> splits into seg 0 (2 rows) + seg 1 (1 row)!
        //    Also write an eager row into thread t1 (`PartitionEager` is disjoint from `AccountRoots`!).
        for i in 0..3u8 {
            alice.act(
                Tier3Action::RowWrite {
                    partition: chat_p.clone(),
                    collection: "messages".into(),
                    key: format!("m{i}"),
                    value: Some(vec![i + 10]),
                },
                [10 + i; 8],
            );
        }
        alice.act(
            Tier3Action::RowWrite {
                partition: thread_p.clone(),
                collection: "replies".into(),
                key: "r1".into(),
                value: Some(b"First reply".to_vec()),
            },
            [14; 8],
        );
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 1_100, 1);

        // 3. Bob syncs, attaches AccountRoots, seg 0 in 1-row bounded staged pages (`P15`),
        //    AND can read child thread `t1` via `through` parent inheritance!
        let seg0 = UnitId::Segment {
            partition: chat_p.clone(),
            collection: "messages".into(),
            segment_index: 0,
        };
        let thread_eager = UnitId::PartitionEager(thread_p.clone());
        bob.attach(UnitId::AccountRoots);
        bob.attach(seg0.clone());
        bob.attach(thread_eager.clone());

        // Page 0 of seg0 (1 of 2 rows): seg0 MUST still report NotAttached (staged is invisible per P15)!
        sync_both(&mut ref_srv, &mut sql_srv, &mut bob, 1_200, 1);
        assert!(bob.has_staged(&seg0));
        assert_eq!(bob.read_unit(&seg0, 1_200).coverage, Coverage::NotAttached);
        // Thread eager unit only had 1 row -> already published via `through` inheritance!
        assert_eq!(bob.read_unit(&thread_eager, 1_200).coverage, Coverage::Held);
        assert_eq!(
            bob.read_unit(&thread_eager, 1_200)
                .rows
                .get(&("replies".into(), "r1".into())),
            Some(&b"First reply".to_vec())
        );

        // Page 1 of seg0 & AccountRoots: publishes atomically!
        sync_both(&mut ref_srv, &mut sql_srv, &mut bob, 1_300, 1);
        assert!(!bob.has_staged(&seg0));
        let seg0_view = bob.read_unit(&seg0, 1_300);
        assert_eq!(seg0_view.coverage, Coverage::Held);
        assert_eq!(seg0_view.rows.len(), 2);

        // Disjoint AccountRoots check: roots live in `AccountRoots`, NOT in `PartitionEager`!
        let roots_view = bob.read_unit(&UnitId::AccountRoots, 1_300);
        assert_eq!(roots_view.coverage, Coverage::Held);
        assert_eq!(
            roots_view.rows.get(&("chats".into(), "c1".into())),
            Some(&b"Room 1".to_vec())
        );
        assert_eq!(
            roots_view.rows.get(&("threads".into(), "t1".into())),
            Some(&b"Thread 1".to_vec())
        );

        // 4. P12 local readership expiry suppression with ZERO network call!
        let expired_view = bob.read_unit(&seg0, 5_000);
        assert_eq!(expired_view.coverage, Coverage::NotAttached);
        assert!(expired_view.rows.is_empty());

        // 5. Alice explicitly revokes Bob -> Bob's next sync detaches `c1` and `t1` atomically (`P12`)!
        alice.act(
            Tier3Action::RevokeMember {
                partition: chat_p.clone(),
                target_account: "bob".into(),
            },
            [30; 8],
        );
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 2_000, 4);
        sync_both(&mut ref_srv, &mut sql_srv, &mut bob, 2_100, 4);
        assert_eq!(bob.read_unit(&seg0, 2_100).coverage, Coverage::NotAttached);
        assert_eq!(
            bob.read_unit(&thread_eager, 2_100).coverage,
            Coverage::NotAttached
        );
    }

    #[test]
    fn finite_keyset_transfer_liveness_under_continuous_same_unit_writes_and_deletes() {
        // Proves `LLP 5000.006 §2.2`: even with `page_rows_limit = 1` and Alice writing & deleting
        // rows on the EXACT unit Bob is attaching between EVERY page, the frozen `catchup_end_pos`
        // terminates finitely and publishes at `catchup_end_pos`, then `behind_units` catches Bob
        // up to `C` with Reference == SQLite byte-for-byte!
        let schema = chat_schema();
        let mut ref_srv = ReferenceTier3Server::new(schema.clone(), 1, true);
        let mut sql_srv = Tier3SqlServer::open_in_memory(schema, 1, true).unwrap();

        let alice_inst = [11u8; 16];
        let bob_inst = [12u8; 16];
        ref_srv.register_installation("alice", alice_inst);
        sql_srv.register_installation("alice", alice_inst).unwrap();
        ref_srv.register_installation("bob", bob_inst);
        sql_srv.register_installation("bob", bob_inst).unwrap();

        let mut alice = Tier3DeviceClient::new("alice", 1, alice_inst);
        let mut bob = Tier3DeviceClient::new("bob", 1, bob_inst);
        let chat_p = PartitionId::Root {
            group: "chats".into(),
            root_id: "busy".into(),
        };
        let eager = UnitId::PartitionEager(chat_p.clone());

        alice.act(
            Tier3Action::CreateRoot {
                group: "chats".into(),
                root_id: "busy".into(),
                parent_partition: None,
                root_value: b"Busy".to_vec(),
            },
            [1; 8],
        );
        alice.act(
            Tier3Action::GrantMember {
                partition: chat_p.clone(),
                target_account: "bob".into(),
                role: Role::Member,
                expires_at: None,
            },
            [2; 8],
        );
        for i in 0..3u8 {
            alice.act(
                Tier3Action::RowWrite {
                    partition: chat_p.clone(),
                    collection: "pins".into(),
                    key: format!("k{i}"),
                    value: Some(format!("v{i}").into_bytes()),
                },
                [20 + i; 8],
            );
        }
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 100, 4);

        bob.attach(eager.clone());
        let mut published = false;
        for step in 0..12u8 {
            // Between EVERY page of Bob's transfer, Alice mutates the exact unit Bob is attaching!
            if step == 1 {
                // Delete an already-scanned row `k0` AND add a brand new row `k_new`!
                alice.act(
                    Tier3Action::RowWrite {
                        partition: chat_p.clone(),
                        collection: "pins".into(),
                        key: "k0".into(),
                        value: None,
                    },
                    [50 + step; 8],
                );
            } else {
                alice.act(
                    Tier3Action::RowWrite {
                        partition: chat_p.clone(),
                        collection: "pins".into(),
                        key: format!("live_{step:02}"),
                        value: Some(vec![step]),
                    },
                    [50 + step; 8],
                );
            }
            sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 200 + i64::from(step), 4);
            sync_both(&mut ref_srv, &mut sql_srv, &mut bob, 200 + i64::from(step), 1);

            if !bob.has_staged(&eager) && bob.held.contains_key(&eager) {
                published = true;
                break;
            }
        }
        assert!(
            published,
            "finite keyset transfer MUST publish in bounded rounds despite continuous same-unit writes!"
        );

        // One final quiet sync catches Bob's `behind_units` up to `C` with exact row equality!
        sync_both(&mut ref_srv, &mut sql_srv, &mut bob, 500, 4);
        assert_eq!(bob.read_unit(&eager, 500).coverage, Coverage::Held);
        assert!(
            !bob.read_unit(&eager, 500)
                .rows
                .contains_key(&("pins".into(), "k0".into())),
            "deleted row k0 MUST have been tombstoned during Catchup!"
        );
        verify_world_promises(&ref_srv, &bob, 500).unwrap();
    }

    #[test]
    fn maintained_root_latest_and_conditional_backfill_are_monotonic_and_byte_identical() {
        let schema = chat_schema();
        let mut ref_srv = ReferenceTier3Server::new(schema.clone(), 1, true);
        let mut sql_srv = Tier3SqlServer::open_in_memory(schema, 1, true).unwrap();

        let alice_inst = [41u8; 16];
        ref_srv.register_installation("alice", alice_inst);
        sql_srv.register_installation("alice", alice_inst).unwrap();
        let mut alice = Tier3DeviceClient::new("alice", 1, alice_inst);
        alice.attach(UnitId::AccountRoots);

        let chat_p = PartitionId::Root {
            group: "chats".into(),
            root_id: "c_lat".into(),
        };
        let mut root_row = Row::new();
        root_row.set(1, FieldValue::Text("General".into()));
        alice.act(
            Tier3Action::CreateRoot {
                group: "chats".into(),
                root_id: "c_lat".into(),
                parent_partition: None,
                root_value: root_row.encode(),
            },
            [1; 8],
        );

        // Write a message row carrying field #4 (made_at = 2_000) -> server maintains root field #5 (`latest`)!
        let mut msg_row = Row::new();
        msg_row.set(1, FieldValue::Text("hello".into()));
        msg_row.set(4, FieldValue::Int(2_000));
        alice.act(
            Tier3Action::RowWrite {
                partition: chat_p.clone(),
                collection: "messages".into(),
                key: "m1".into(),
                value: Some(msg_row.encode()),
            },
            [2; 8],
        );
        // Now submit a STALE Tier-3 ConditionalBackfill with 1_500 -> MUST NOT regress `latest` (2_000)!
        alice.act(
            Tier3Action::ConditionalBackfill {
                partition: chat_p.clone(),
                collection: "chats".into(),
                key: "c_lat".into(),
                field_number: 5,
                monotonic_i64: 1_500,
            },
            [3; 8],
        );
        // Submit a NEWER ConditionalBackfill with 2_500 -> MUST advance `latest` to 2_500!
        alice.act(
            Tier3Action::ConditionalBackfill {
                partition: chat_p.clone(),
                collection: "chats".into(),
                key: "c_lat".into(),
                field_number: 5,
                monotonic_i64: 2_500,
            },
            [4; 8],
        );
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 100, 8);
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 101, 8);

        let roots_view = alice.read_unit(&UnitId::AccountRoots, 101);
        let raw_root = roots_view
            .rows
            .get(&("chats".into(), "c_lat".into()))
            .expect("root row present in AccountRoots");
        let decoded = Row::decode(raw_root).expect("valid numbered-field root row");
        assert_eq!(decoded.get(5), Some(&FieldValue::Int(2_500)));

        // O(1) DeleteRoot removes root from AccountRoots cleanly!
        alice.act(
            Tier3Action::DeleteRoot {
                partition: chat_p.clone(),
            },
            [5; 8],
        );
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 102, 8);
        assert!(
            !alice
                .read_unit(&UnitId::AccountRoots, 102)
                .rows
                .contains_key(&("chats".into(), "c_lat".into()))
        );
    }

    #[test]
    fn attached_version_zero_bloat_and_max_reply_bytes_deferral_match_reference() {
        let schema = chat_schema();
        let mut ref_srv = ReferenceTier3Server::new(schema.clone(), 1, true);
        let mut sql_srv = Tier3SqlServer::open_in_memory(schema, 1, true).unwrap();

        let alice_inst = [51u8; 16];
        ref_srv.register_installation("alice", alice_inst);
        sql_srv.register_installation("alice", alice_inst).unwrap();
        let mut alice = Tier3DeviceClient::new("alice", 1, alice_inst);

        // First sync registers `attached_version = 1`.
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 100, 8);
        assert!(alice.attached_version >= 1);

        // Next sync MUST send `attached_units: []` (zero wire bloat!) and succeed!
        let poll_req = alice.prepare_request(8);
        assert!(
            poll_req.attached_units.is_empty(),
            "steady-state poll MUST omit attached_units when attached_version is set!"
        );
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 101, 8);

        // Create two chats and attach both, then squeeze `max_reply_bytes` so second unit is deferred!
        for id in ["d1", "d2"] {
            let p = PartitionId::Root {
                group: "chats".into(),
                root_id: id.into(),
            };
            alice.act(
                Tier3Action::CreateRoot {
                    group: "chats".into(),
                    root_id: id.into(),
                    parent_partition: None,
                    root_value: b"root".to_vec(),
                },
                [id.as_bytes()[1]; 8],
            );
            alice.attach(UnitId::PartitionEager(p));
        }
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 102, 8);
        // Write 2 KiB payload to BOTH eager units!
        for (i, id) in ["d1", "d2"].into_iter().enumerate() {
            let p = PartitionId::Root {
                group: "chats".into(),
                root_id: id.into(),
            };
            alice.act(
                Tier3Action::RowWrite {
                    partition: p,
                    collection: "big".into(),
                    key: "blob".into(),
                    value: Some(vec![0xAB; 2048]),
                },
                [80 + i as u8; 8],
            );
        }
        alice.max_reply_bytes = 2500;
        let r_def = sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 103, 8);
        if let Tier3SyncReply::Ok(resp) = r_def {
            assert_eq!(resp.unit_deltas.len(), 1);
            assert_eq!(resp.deferred_units.len(), 1);
        }
        // Deferred unit is now `Behind` and reported in `behind_units`; next sync drains it!
        let next_req = alice.prepare_request(8);
        assert_eq!(next_req.behind_units.len(), 1);
        sync_both(&mut ref_srv, &mut sql_srv, &mut alice, 104, 8);
        assert!(alice.prepare_request(8).behind_units.is_empty());
    }

    #[test]
    fn disclosure_non_interference_llp_5000_8_4() {
        // Two histories differing ONLY in partitions Viewer B cannot read (with equal event counts)
        // MUST give Viewer B byte-for-byte identical replies (`LLP 5000` §8.4)!
        let schema = chat_schema();
        let run_world = |secret_payload: &[u8]| -> (Vec<u8>, Vec<u8>) {
            let mut ref_srv = ReferenceTier3Server::new(schema.clone(), 1, true);
            let mut sql_srv = Tier3SqlServer::open_in_memory(schema.clone(), 1, true).unwrap();
            let a_inst = [1u8; 16];
            let b_inst = [2u8; 16];
            ref_srv.register_installation("alice", a_inst);
            sql_srv.register_installation("alice", a_inst).unwrap();
            ref_srv.register_installation("bob", b_inst);
            sql_srv.register_installation("bob", b_inst).unwrap();

            let mut alice = Tier3DeviceClient::new("alice", 1, a_inst);
            let bob = Tier3DeviceClient::new("bob", 1, b_inst);

            alice.act(
                Tier3Action::CreateRoot {
                    group: "chats".into(),
                    root_id: "secret".into(),
                    parent_partition: None,
                    root_value: secret_payload.to_vec(),
                },
                [7; 8],
            );
            alice.act(
                Tier3Action::RowWrite {
                    partition: PartitionId::Root {
                        group: "chats".into(),
                        root_id: "secret".into(),
                    },
                    collection: "messages".into(),
                    key: "k1".into(),
                    value: Some(secret_payload.to_vec()),
                },
                [8; 8],
            );
            let areq = alice.prepare_request(8);
            let _ = ref_srv.handle_sync("alice", 100, &areq);
            let _ = sql_srv.handle_sync("alice", 100, &areq).unwrap();

            let breq = bob.prepare_request(8);
            let br_ref = ref_srv.handle_sync("bob", 200, &breq).encode_canonical();
            let br_sql = sql_srv
                .handle_sync("bob", 200, &breq)
                .unwrap()
                .encode_canonical();
            assert_eq!(br_ref, br_sql);
            (br_ref, br_sql)
        };

        let (b1_ref, b1_sql) = run_world(b"TOP-SECRET-ALPHA");
        let (b2_ref, b2_sql) = run_world(b"DIFFERENT-SECRET-OMEGA-99999");
        assert_eq!(b1_ref, b2_ref, "LLP 5000 §8.4 violation on Reference server!");
        assert_eq!(b1_sql, b2_sql, "LLP 5000 §8.4 violation on SQLite server!");
    }

    #[test]
    fn restore_p13_chain_reconciliation_copied_store_p14_and_seeded_faults_are_caught() {
        let schema = chat_schema();
        let mut srv = ReferenceTier3Server::new(schema.clone(), 1, false);
        let inst = [9u8; 16];
        srv.register_installation("alice", inst);
        let mut dev = Tier3DeviceClient::new("alice", 1, inst);

        // Save & sync action #1 (`pos = 1`, archive durable through `D = 1`), then action #2 (`pos = 2`, NOT archived!).
        dev.act(
            Tier3Action::RowWrite {
                partition: PartitionId::Account("alice".into()),
                collection: "notes".into(),
                key: "n1".into(),
                value: Some(b"hello".to_vec()),
            },
            [1; 8],
        );
        let r1 = srv.handle_sync("alice", 10, &dev.prepare_request(4));
        dev.install_reply(&r1, None).unwrap();
        srv.advance_durable(1);
        assert_eq!(dev.f, 1);

        // P14 Copied store: clone device store before saving divergent actions on each copy!
        let mut copy_a = dev.clone();
        let mut copy_b = dev.clone();
        copy_a.act(
            Tier3Action::RowWrite {
                partition: PartitionId::Account("alice".into()),
                collection: "notes".into(),
                key: "n2".into(),
                value: Some(b"from-copy-a".to_vec()),
            },
            [2; 8],
        );
        copy_b.act(
            Tier3Action::RowWrite {
                partition: PartitionId::Account("alice".into()),
                collection: "notes".into(),
                key: "n2".into(),
                value: Some(b"from-copy-b".to_vec()),
            },
            [3; 8],
        );
        let ra = srv.handle_sync("alice", 20, &copy_a.prepare_request(4));
        copy_a.install_reply(&ra, None).unwrap();
        assert_eq!(copy_a.f, 2);

        // Copy B hits server -> server MUST detect CopiedStore (`P14`)!
        let rb = srv.handle_sync("alice", 25, &copy_b.prepare_request(4));
        assert!(matches!(
            rb,
            Tier3SyncReply::Refused(Tier3Refusal::CopiedStore { .. })
        ));
        let fresh_inst = [10u8; 16];
        srv.register_installation("alice", fresh_inst);
        copy_b.install_reply(&rb, Some(fresh_inst)).unwrap();
        assert_eq!(copy_b.copied_store_reports, 1);
        let rb2 = srv.handle_sync("alice", 30, &copy_b.prepare_request(4));
        copy_b.install_reply(&rb2, None).unwrap();
        verify_world_promises(&srv, &copy_b, 30).unwrap();

        // P13 + LLP 5000.006 §5.5: restore server to `pos = 1` (D = 1) with new incarnation 2!
        // Action #1 is preserved at frontier=1; action #2 was post-D and MUST replay WITHOUT
        // renumbering action #1!
        srv.restore_to_position(1, 2).unwrap();
        let r_stale = srv.handle_sync("alice", 40, &copy_a.prepare_request(4));
        assert!(matches!(
            r_stale,
            Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
                server_incarnation: 2,
                restored_frontier: 1,
                ..
            })
        ));
        copy_a.install_reply(&r_stale, None).unwrap();
        assert_eq!(copy_a.restored_reports, 1);
        assert_eq!(
            copy_a.f, 1,
            "chain-equality restore MUST preserve pre-D frontier=1 without renumbering!"
        );
        let req_after = copy_a.prepare_request(4);
        assert_eq!(req_after.first_number, 2);
        assert_eq!(req_after.actions.len(), 1);
        let r_replayed = srv.handle_sync("alice", 45, &req_after);
        copy_a.install_reply(&r_replayed, None).unwrap();
        assert_eq!(copy_a.f, 2);
        verify_world_promises(&srv, &copy_a, 45).unwrap();

        // Seeded wrong versions MUST each be caught by the oracle (`LLP 5000.000` §8)!
        // 1. Seeded P6 double-lay fault:
        let mut bad_p6 = copy_a.clone();
        bad_p6.act(
            Tier3Action::RowWrite {
                partition: PartitionId::Account("alice".into()),
                collection: "notes".into(),
                key: "n1".into(),
                value: None,
            },
            [55; 8],
        );
        let r_del = srv.handle_sync("alice", 50, &bad_p6.prepare_request(4));
        bad_p6.install_reply(&r_del, None).unwrap();
        bad_p6.decided.insert(
            999,
            DecidedRecordEntry {
                action: Tier3SubmittedAction {
                    salt: [1; 8],
                    action: Tier3Action::RowWrite {
                        partition: PartitionId::Account("alice".into()),
                        collection: "notes".into(),
                        key: "ghost".into(),
                        value: Some(b"reapplied".to_vec()),
                    },
                },
                outcome: Tier3Outcome {
                    number: 999,
                    accepted: true,
                    reason: 0,
                    position: 1,
                    chain: [0; 32],
                    written_units: Vec::new(),
                    server_stamps: Vec::new(),
                },
            },
        );
        bad_p6.seed_p6_double_lay = true;
        assert!(
            verify_world_promises(&srv, &bad_p6, 50)
                .unwrap_err()
                .contains("P6/P7")
        );

        // 2. Seeded P7 two-cuts tear:
        let mut bad_p7_srv = ReferenceTier3Server::new(schema.clone(), 1, true);
        bad_p7_srv.seeded_fault = SeededFault::P7TwoCutsTear;
        bad_p7_srv.register_installation("alice", [21u8; 16]);
        let mut dev7 = Tier3DeviceClient::new("alice", 1, [21u8; 16]);
        dev7.act(
            Tier3Action::RowWrite {
                partition: PartitionId::Account("alice".into()),
                collection: "notes".into(),
                key: "k".into(),
                value: Some(b"v".to_vec()),
            },
            [1; 8],
        );
        let r7 = bad_p7_srv.handle_sync("alice", 10, &dev7.prepare_request(4));
        dev7.install_reply(&r7, None).unwrap();
        assert!(
            verify_world_promises(&bad_p7_srv, &dev7, 10)
                .unwrap_err()
                .contains("P7")
        );

        // 3. Seeded P12 delayed detach:
        let mut bad_p12_srv = ReferenceTier3Server::new(schema.clone(), 1, true);
        bad_p12_srv.register_installation("alice", [31u8; 16]);
        bad_p12_srv.register_installation("bob", [32u8; 16]);
        let mut a12 = Tier3DeviceClient::new("alice", 1, [31u8; 16]);
        let mut b12 = Tier3DeviceClient::new("bob", 1, [32u8; 16]);
        let cp = PartitionId::Root {
            group: "chats".into(),
            root_id: "r12".into(),
        };
        a12.act(
            Tier3Action::CreateRoot {
                group: "chats".into(),
                root_id: "r12".into(),
                parent_partition: None,
                root_value: b"x".to_vec(),
            },
            [1; 8],
        );
        a12.act(
            Tier3Action::GrantMember {
                partition: cp.clone(),
                target_account: "bob".into(),
                role: Role::Member,
                expires_at: None,
            },
            [2; 8],
        );
        let ra12 = bad_p12_srv.handle_sync("alice", 10, &a12.prepare_request(4));
        a12.install_reply(&ra12, None).unwrap();
        b12.attach(UnitId::PartitionEager(cp.clone()));
        let rb12 = bad_p12_srv.handle_sync("bob", 11, &b12.prepare_request(4));
        b12.install_reply(&rb12, None).unwrap();
        bad_p12_srv.seeded_fault = SeededFault::P12DelayDetach;
        a12.act(
            Tier3Action::RevokeMember {
                partition: cp.clone(),
                target_account: "bob".into(),
            },
            [3; 8],
        );
        let ra12_2 = bad_p12_srv.handle_sync("alice", 12, &a12.prepare_request(4));
        a12.install_reply(&ra12_2, None).unwrap();
        let rb12_bad = bad_p12_srv.handle_sync("bob", 13, &b12.prepare_request(4));
        b12.install_reply(&rb12_bad, None).unwrap();
        assert!(
            verify_world_promises(&bad_p12_srv, &b12, 13)
                .unwrap_err()
                .contains("P12")
        );

        // 4. Seeded P13 reuse-incarnation fault:
        let mut bad_p13_srv = ReferenceTier3Server::new(schema, 7, true);
        bad_p13_srv.seeded_fault = SeededFault::P13ReuseIncarnation;
        bad_p13_srv.restore_to_position(0, 8).unwrap();
        assert_eq!(bad_p13_srv.incarnation(), 7, "seeded P13 reused incarnation");
    }

    #[test]
    fn commit_group_log_pruning_and_off_writer_wal_snapshot_parity() {
        let dir = std::env::temp_dir().join(format!(
            "sb6-t3-wal-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db_path = dir.join("tier3.sqlite");
        let schema = chat_schema();
        let mut srv =
            Tier3SqlServer::open_with_mode(&db_path, schema, 1, DurabilityModeFlag::AsyncArchive)
                .unwrap();
        let inst = [77u8; 16];
        srv.register_installation("alice", inst).unwrap();
        let mut alice = Tier3DeviceClient::new("alice", 1, inst);

        // Group-commit 3 actions in ONE `PRAGMA synchronous = FULL` transaction!
        for i in 0..3u8 {
            alice.act(
                Tier3Action::RowWrite {
                    partition: PartitionId::Account("alice".into()),
                    collection: "notes".into(),
                    key: format!("n{i}"),
                    value: Some(vec![i + 1]),
                },
                [i; 8],
            );
        }
        let r1 = srv.handle_sync("alice", 100, &alice.prepare_request(8)).unwrap();
        alice.install_reply(&r1, None).unwrap();
        assert_eq!(srv.position(), 3);
        assert_eq!(srv.durable_position(), 0);

        // One durable commit-group span `[1, 3]` queued for the archive shipper!
        let batches = srv.read_unshipped_commit_batches(0, 16).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].batch_start, 1);
        assert_eq!(batches[0].batch_end, 3);
        assert_eq!(batches[0].records.len(), 3);

        // Advance `D = 3` -> prunes `t3_logical_log` and `t3_commit_batches` cleanly!
        assert_eq!(srv.advance_durable(3).unwrap(), 3);
        assert!(srv.read_unshipped_commit_batches(0, 16).unwrap().is_empty());

        // Off-writer `SQLITE_OPEN_READ_ONLY` WAL snapshot reply MUST match writer `handle_sync`!
        let ro_conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        let poll_req = alice.prepare_request(8);
        let (snap_pos, wal_reply) = build_reply_from_wal_snapshot(
            &ro_conn,
            &|pos| srv.snapshot_at(pos),
            "alice",
            101,
            &poll_req,
        )
        .unwrap();
        assert_eq!(snap_pos, 3);
        let writer_reply = srv.handle_sync("alice", 101, &poll_req).unwrap();
        assert_eq!(
            wal_reply.encode_canonical(),
            writer_reply.encode_canonical(),
            "Off-writer WAL snapshot reply MUST match writer handle_sync byte-for-byte!"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn llp_5000_section_9_speed_budgets_801_partitions_idle_and_3_changed() {
        let schema = chat_schema();
        let mut srv = Tier3SqlServer::open_in_memory(schema, 1, true).unwrap();
        let alice_inst = [1u8; 16];
        let other_inst = [2u8; 16];
        srv.register_installation("alice", alice_inst).unwrap();
        srv.register_installation("other", other_inst).unwrap();

        // Create 801 partitions owned by Alice so Alice attaches all 801 units!
        let mut attached = Vec::with_capacity(801);
        let mut alice_chain = genesis_chain(&alice_inst, 1);
        let mut num = 0u64;
        for i in 0..801usize {
            let act = Tier3Action::CreateRoot {
                group: "chats".into(),
                root_id: format!("p{i:04}"),
                parent_partition: None,
                root_value: b"ok".to_vec(),
            };
            let salt = [(i & 0xff) as u8, ((i >> 8) & 0xff) as u8, 0, 0, 0, 0, 0, 1];
            let prev_chain = alice_chain;
            alice_chain = next_chain(&alice_chain, &salt, &act.encode_binary());
            num += 1;
            let req = Tier3SyncRequest {
                incarnation: 1,
                installation: alice_inst,
                schema_family: 1,
                schema_revision: 1,
                base: srv.position(),
                first_number: num,
                chain: prev_chain,
                attached_version: 0,
                attached_digest: attached_units_digest(&[]),
                behind_units: vec![],
                attached_units: vec![],
                want_attach: vec![],
                want_release: vec![],
                transfers: vec![],
                max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
                page_rows_limit: 16,
                actions: vec![Tier3SubmittedAction { salt, action: act }],
            };
            let _ = srv.handle_sync("alice", 100, &req).unwrap();
            attached.push(UnitId::PartitionEager(PartitionId::Root {
                group: "chats".into(),
                root_id: format!("p{i:04}"),
            }));
        }

        // Register Alice's 801-unit attached set ONCE -> steady-state polls carry `attached_version`!
        let att_digest = attached_units_digest(&attached);
        let init_att_reply = srv
            .handle_sync(
                "alice",
                150,
                &Tier3SyncRequest {
                    incarnation: 1,
                    installation: alice_inst,
                    schema_family: 1,
                    schema_revision: 1,
                    base: srv.position(),
                    first_number: num + 1,
                    chain: alice_chain,
                    attached_version: 0,
                    attached_digest: att_digest,
                    behind_units: vec![],
                    attached_units: attached.clone(),
                    want_attach: vec![],
                    want_release: vec![],
                    transfers: vec![],
                    max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
                    page_rows_limit: 16,
                    actions: vec![],
                },
            )
            .unwrap();
        let att_version = match init_att_reply {
            Tier3SyncReply::Ok(r) => r.attached_version,
            other => panic!("expected Ok registering attached set, got {other:?}"),
        };

        // Unrelated commit by `other` advances global position by 1!
        let other_act = Tier3Action::RowWrite {
            partition: PartitionId::Account("other".into()),
            collection: "notes".into(),
            key: "k".into(),
            value: Some(b"unrelated".to_vec()),
        };
        let other_salt = [9u8; 8];
        let base_before_unrelated = srv.position();
        let _ = srv
            .handle_sync(
                "other",
                200,
                &Tier3SyncRequest {
                    incarnation: 1,
                    installation: other_inst,
                    schema_family: 1,
                    schema_revision: 1,
                    base: base_before_unrelated,
                    first_number: 1,
                    chain: genesis_chain(&other_inst, 1),
                    attached_version: 0,
                    attached_digest: attached_units_digest(&[]),
                    behind_units: vec![],
                    attached_units: vec![],
                    want_attach: vec![],
                    want_release: vec![],
                    transfers: vec![],
                    max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
                    page_rows_limit: 16,
                    actions: vec![Tier3SubmittedAction {
                        salt: other_salt,
                        action: other_act,
                    }],
                },
            )
            .unwrap();
        assert!(
            srv.last_decision_statements() <= 22,
            "SQLite statements per decided row ({}) > 22",
            srv.last_decision_statements()
        );

        // Measure zero-bloat idle reply for Alice with 801 attached partitions after unrelated commit!
        let idle_req = Tier3SyncRequest {
            incarnation: 1,
            installation: alice_inst,
            schema_family: 1,
            schema_revision: 1,
            base: base_before_unrelated,
            first_number: num + 1,
            chain: alice_chain,
            attached_version: att_version,
            attached_digest: att_digest,
            behind_units: vec![],
            attached_units: vec![],
            want_attach: vec![],
            want_release: vec![],
            transfers: vec![],
            max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
            page_rows_limit: 16,
            actions: vec![],
        };
        let mut samples_us = Vec::with_capacity(21);
        for _ in 0..21 {
            let t0 = Instant::now();
            let reply = srv.handle_sync("alice", 201, &idle_req).unwrap();
            let elapsed_us = t0.elapsed().as_micros();
            assert_eq!(
                srv.last_reply_sql_queries(),
                0,
                "idle reply MUST execute 0 SQLite queries!"
            );
            if let Tier3SyncReply::Ok(resp) = reply {
                assert!(resp.unit_deltas.is_empty());
            } else {
                panic!("expected Ok reply");
            }
            samples_us.push(elapsed_us);
        }
        samples_us.sort_unstable();
        let median_idle_us = samples_us[samples_us.len() / 2];
        let budget_us: u128 = if cfg!(debug_assertions) { 2_000 } else { 100 };
        assert!(
            median_idle_us <= budget_us,
            "801-partition idle reply median {median_idle_us}us exceeded {budget_us}us"
        );

        // Now modify 3 of Alice's 801 partitions and verify ONLY those 3 are queried!
        let base_before_3 = srv.position();
        for idx in [10usize, 400, 800] {
            let act = Tier3Action::RowWrite {
                partition: PartitionId::Root {
                    group: "chats".into(),
                    root_id: format!("p{idx:04}"),
                },
                collection: "meta".into(),
                key: "title".into(),
                value: Some(b"updated".to_vec()),
            };
            let salt = [77, idx as u8, 0, 0, 0, 0, 0, 2];
            let prev_chain = alice_chain;
            alice_chain = next_chain(&alice_chain, &salt, &act.encode_binary());
            num += 1;
            let _ = srv
                .handle_sync(
                    "alice",
                    300,
                    &Tier3SyncRequest {
                        incarnation: 1,
                        installation: alice_inst,
                        schema_family: 1,
                        schema_revision: 1,
                        base: srv.position(),
                        first_number: num,
                        chain: prev_chain,
                        attached_version: att_version,
                        attached_digest: att_digest,
                        behind_units: vec![],
                        attached_units: vec![],
                        want_attach: vec![],
                        want_release: vec![],
                        transfers: vec![],
                        max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
                        page_rows_limit: 16,
                        actions: vec![Tier3SubmittedAction { salt, action: act }],
                    },
                )
                .unwrap();
        }
        let changed_req = Tier3SyncRequest {
            incarnation: 1,
            installation: alice_inst,
            schema_family: 1,
            schema_revision: 1,
            base: base_before_3,
            first_number: num + 1,
            chain: alice_chain,
            attached_version: att_version,
            attached_digest: att_digest,
            behind_units: vec![],
            attached_units: vec![],
            want_attach: vec![],
            want_release: vec![],
            transfers: vec![],
            max_reply_bytes: DEFAULT_MAX_REPLY_BYTES,
            page_rows_limit: 16,
            actions: vec![],
        };
        let mut changed_samples_us = Vec::with_capacity(11);
        for _ in 0..11 {
            let t0 = Instant::now();
            let reply3 = srv.handle_sync("alice", 301, &changed_req).unwrap();
            let dt = t0.elapsed().as_micros();
            // 3 changed units * 2 queries (rows + gone) = 6 queries (NOT 1,602 queries!).
            assert_eq!(srv.last_reply_sql_queries(), 6);
            if let Tier3SyncReply::Ok(resp) = reply3 {
                assert_eq!(resp.unit_deltas.len(), 3);
            } else {
                panic!("expected Ok reply");
            }
            changed_samples_us.push(dt);
        }
        changed_samples_us.sort_unstable();
        let median_3changed_us = changed_samples_us[changed_samples_us.len() / 2];
        let changed_budget_us: u128 = if cfg!(debug_assertions) { 5_000 } else { 400 };
        eprintln!(
            "LLP 5000 §9 readings: idle_801_median={median_idle_us}us (<=100us release), changed_3_of_801_median={median_3changed_us}us (<=400us release), decision_stmts={}",
            srv.last_decision_statements()
        );
        assert!(
            median_3changed_us <= changed_budget_us,
            "3-of-801 changed reply median {median_3changed_us}us exceeded {changed_budget_us}us"
        );
    }
}
