//! Immutable numbered release manifests, four-tier schema upgrade classification
//! (`LLP 5000.007 D4`), closed rule-engine metadata (`LLP 5000.007 D5`), and
//! Tier-3 multi-partition holding/bounds/maintained-field declarations (`LLP 5000.006`).

// @ref LLP 5000.007#d4-four-tier-schema-upgrade-classification--immutable-releases-llp-5000-6 — strict four-tier upgrade classification
// @ref LLP 5000.007#d5-closed-rule-engine-73--durable-d-gated-two-phase-supervised-worker-74 — closed rule engine enum rejecting un-metered native traits
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use snapback6_wire::Digest32;
use snapback6_wire::row::{FieldValue, Operation, Row};
use snapback6_wire::rules::{ClosedFormOp, compute_rule_image_digest, validate_op};

use crate::{Audience, Convergence, Schema, SchemaError, check_upgrade, validate};

/// Hard cap on collections per group ensuring Phase-A detach-first `Mark(Hole)` + `AccountRoots`
/// removal for any single partition always fits Exact3's 4,096 B light-batch cap (`LLP 5000.006 §3.2`).
pub const MAX_COLLECTIONS_PER_GROUP: usize = 16;

/// Closed rule-engine set (`LLP 5000.007 D5`, `LLP 5000.004 D1 Part B`).
/// Open un-metered native Rust rule traits linked into the server binary are forbidden.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RuleEngineKind {
    #[default]
    Declared,
    /// Reserved for deterministic lowered operation bytecode (Exact3 LLP 1203.002).
    ClosedForm,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LazyHoldingSpec {
    pub hold_newest: u32,
    pub max_unit_bytes: u32,
    pub max_rows: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintainedFieldSpec {
    pub root_collection: String,
    pub root_field_number: u32,
    pub source_collection: String,
    pub source_field_number: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FieldBounds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_i64: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_i64: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_len: Option<usize>,
}

/// Multi-partition holding, `through` inheritance, Exact3 order, and maintained-field declarations
/// attached to a group in a [`ReleaseManifest`].
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GroupTopologySpec {
    #[serde(default)]
    pub by_root: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_collection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_parent: Option<String>,
    /// Declared order fields per collection (changes alter Exact3 `storage_layout_digest` -> Tier 4!).
    #[serde(default)]
    pub collection_orders: BTreeMap<String, Vec<u32>>,
    /// Lazy/spanned holding policies per collection (allowed on `Members`, `Account`, and `Everyone`).
    #[serde(default)]
    pub lazy_collections: BTreeMap<String, LazyHoldingSpec>,
    #[serde(default)]
    pub maintained_fields: Vec<MaintainedFieldSpec>,
}

/// Server-only secondary index invisible to client wire and Exact3 storage layout (Tier 2).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ServerIndexSpec {
    pub name: String,
    pub collection: String,
    pub field_numbers: Vec<u32>,
}

/// Immutable numbered release bundle activated at one SQLite position (`LLP 5000 §6.4`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub release_id: u64,
    pub schema: Schema,
    #[serde(default)]
    pub rule_engine: RuleEngineKind,
    /// Canonical SHA-256 digest of `operations` when `rule_engine == RuleEngineKind::ClosedForm`
    /// (`LLP 5000.008 §3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_image_digest: Option<Digest32>,
    /// Declared closed-form operations keyed by permanent non-zero `op_id` (`LLP 5000.008 D1`).
    #[serde(default)]
    pub operations: BTreeMap<u32, ClosedFormOp>,
    /// Permanent, never-reused author-assigned refusal codes (`1..=65535`, `LLP 5000.008 D3`).
    #[serde(default)]
    pub app_reasons: BTreeMap<u16, String>,
    #[serde(default)]
    pub topology: BTreeMap<String, GroupTopologySpec>,
    #[serde(default)]
    pub field_bounds: BTreeMap<(String, u32), FieldBounds>,
    #[serde(default)]
    pub server_indexes: Vec<ServerIndexSpec>,
    #[serde(default)]
    pub retired_fields: BTreeMap<String, BTreeSet<u32>>,
}

impl ReleaseManifest {
    /// Collections closed to raw generic `RowWrite`/`RowOp` because at least one declared
    /// [`ClosedFormOp`] writes them (`LLP 5000.008 D1`, `LLP 1203.002 D3`).
    pub fn closed_collections(&self) -> BTreeSet<&str> {
        let mut out = BTreeSet::new();
        for op in self.operations.values() {
            for c in &op.writes_collections {
                out.insert(c.as_str());
            }
        }
        out
    }

    /// Compute and stamp `rule_image_digest` for `RuleEngineKind::ClosedForm`.
    pub fn with_computed_rule_digest(mut self) -> Result<Self, SchemaError> {
        let digest = compute_rule_image_digest(&self.operations)
            .map_err(|e| SchemaError::UpgradeViolation(format!("invalid ClosedFormOp: {e:?}")))?;
        self.rule_engine = RuleEngineKind::ClosedForm;
        self.rule_image_digest = Some(digest);
        Ok(self)
    }
}

/// Four-tier upgrade classification strictly aligned with wire & Exact3 `storage_layout_digest`
/// (`LLP 5000.007 D4`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpgradeTier {
    /// Tier 1: O(1) activation flip at one position, zero generation reset, zero refetch.
    InstantCompatible,
    /// Tier 2: Server-internal state only (SQLite indexes/caches); requires async prepare before O(1) flip.
    PreparedServerOnly { indexes_to_build: Vec<String> },
    /// Tier 3: Additive client-visible or maintained fields activated via Tier 1, then populated
    /// by conditional monotonic post-activation service writes at positions > activation_pos.
    AdditiveWithServiceBackfill {
        fields_to_backfill: Vec<(String, u32)>,
        indexes_to_build: Vec<String>,
    },
    /// Tier 4: New schema family required (converts old-family pending outbox to `FAMILY_RETIRED`
    /// kept refusals per LLP 5000.005 D2).
    IncompatibleNewFamily { reasons: Vec<String> },
}

pub fn validate_release(manifest: &ReleaseManifest) -> Result<(), SchemaError> {
    if manifest.release_id == 0 {
        return Err(SchemaError::ZeroVersion);
    }
    validate(&manifest.schema)?;
    for (gname, group) in &manifest.schema.groups {
        if group.collections.len() > MAX_COLLECTIONS_PER_GROUP {
            return Err(SchemaError::UpgradeViolation(format!(
                "group `{gname}` has {} collections, exceeding MAX_COLLECTIONS_PER_GROUP ({MAX_COLLECTIONS_PER_GROUP})",
                group.collections.len()
            )));
        }
    }
    for (gname, topo) in &manifest.topology {
        let Some(group) = manifest.schema.groups.get(gname) else {
            return Err(SchemaError::UpgradeViolation(format!(
                "topology references unknown group `{gname}`"
            )));
        };
        if let Some(parent) = &topo.through_parent
            && !manifest.schema.groups.contains_key(parent)
        {
            return Err(SchemaError::UpgradeViolation(format!(
                "group `{gname}` references unknown through_parent `{parent}`"
            )));
        }
        if topo.by_root && group.audience != Audience::Members {
            return Err(SchemaError::UpgradeViolation(format!(
                "by_root group `{gname}` must have Audience::Members"
            )));
        }
        for cname in topo.lazy_collections.keys() {
            if !group.collections.contains_key(cname) {
                return Err(SchemaError::UpgradeViolation(format!(
                    "lazy collection `{cname}` not in group `{gname}`"
                )));
            }
        }
        for mf in &topo.maintained_fields {
            if !group.collections.contains_key(&mf.root_collection)
                || !group.collections.contains_key(&mf.source_collection)
            {
                return Err(SchemaError::UpgradeViolation(format!(
                    "maintained field in `{gname}` references unknown collection"
                )));
            }
        }
    }
    for (cname, retired) in &manifest.retired_fields {
        if let Some((_, _, coll)) = manifest.schema.find_collection(cname) {
            for f in &coll.fields {
                if retired.contains(&f.number) {
                    return Err(SchemaError::UpgradeViolation(format!(
                        "retired field #{} reused in active collection `{cname}`",
                        f.number
                    )));
                }
            }
        }
    }
    // Validate `LLP 5000.008` ClosedForm operations, permanent `app_reasons`, convergence fence,
    // and `rule_image_digest`.
    if manifest.app_reasons.contains_key(&0) {
        return Err(SchemaError::UpgradeViolation(
            "app_reasons code 0 is reserved and forbidden".into(),
        ));
    }
    if manifest.rule_engine == RuleEngineKind::Declared && !manifest.operations.is_empty() {
        return Err(SchemaError::UpgradeViolation(
            "RuleEngineKind::Declared release cannot carry ClosedForm operations".into(),
        ));
    }
    for (&op_id, op) in &manifest.operations {
        if op.op_id != op_id {
            return Err(SchemaError::UpgradeViolation(format!(
                "operation map key {op_id} does not match op.op_id {}",
                op.op_id
            )));
        }
        validate_op(op).map_err(|e| {
            SchemaError::UpgradeViolation(format!("invalid ClosedFormOp {op_id}: {e:?}"))
        })?;
        for app_code in op.referenced_app_codes() {
            if !manifest.app_reasons.contains_key(&app_code) {
                return Err(SchemaError::UpgradeViolation(format!(
                    "ClosedFormOp {op_id} references undeclared app_reason code {app_code}"
                )));
            }
        }
        for cname in &op.writes_collections {
            let Some((_, _, coll)) = manifest.schema.find_collection(cname) else {
                return Err(SchemaError::UpgradeViolation(format!(
                    "ClosedFormOp {op_id} writes unknown collection `{cname}`"
                )));
            };
            // Convergence fence (`LLP 5000.008 D1`): closed-form ops cannot target semilattice collections!
            if coll.convergence != Convergence::None {
                return Err(SchemaError::UpgradeViolation(format!(
                    "ClosedFormOp {op_id} cannot write convergent collection `{cname}` ({:?})",
                    coll.convergence
                )));
            }
        }
    }
    if manifest.rule_engine == RuleEngineKind::ClosedForm {
        let expected = compute_rule_image_digest(&manifest.operations).map_err(|e| {
            SchemaError::UpgradeViolation(format!("compute rule_image_digest: {e:?}"))
        })?;
        if manifest.rule_image_digest != Some(expected) {
            return Err(SchemaError::UpgradeViolation(
                "ClosedForm release rule_image_digest missing or mismatched".into(),
            ));
        }
    }
    Ok(())
}

/// Classify a release transition strictly into one of the four `LLP 5000.007 D4` tiers.
pub fn classify_upgrade(
    active: &ReleaseManifest,
    next: &ReleaseManifest,
) -> Result<UpgradeTier, SchemaError> {
    validate_release(active)?;
    validate_release(next)?;
    if next.release_id <= active.release_id {
        return Err(SchemaError::UpgradeViolation(
            "release_id must strictly increase".into(),
        ));
    }
    if next.schema.family < active.schema.family {
        return Err(SchemaError::UpgradeViolation(
            "schema family cannot decrease".into(),
        ));
    }

    let mut incompatible_reasons = Vec::new();
    if next.schema.family > active.schema.family {
        incompatible_reasons.push(format!(
            "explicit schema family bump {} -> {}",
            active.schema.family, next.schema.family
        ));
        return Ok(UpgradeTier::IncompatibleNewFamily {
            reasons: incompatible_reasons,
        });
    }

    // Check core schema invariants first (enums, field types, joins, audiences, read functions).
    if let Err(SchemaError::UpgradeViolation(msg)) = check_upgrade(&active.schema, &next.schema) {
        incompatible_reasons.push(msg);
    }

    // Retired field numbers can never be un-retired.
    for (cname, old_retired) in &active.retired_fields {
        let new_retired = next.retired_fields.get(cname);
        for &num in old_retired {
            if !new_retired.is_some_and(|s| s.contains(&num)) {
                incompatible_reasons.push(format!(
                    "retired field #{num} dropped from retired set on `{cname}`"
                ));
            }
        }
    }

    // `LLP 5000.008 D6` (Panel Fork C consensus):
    // - Permanent `app_reasons` codes cannot be removed or renamed within a schema family.
    // - Existing `op_id`s cannot be removed or have their parameter signature / partition count
    //   mutated in place (use a refuse-always body to retire or allocate a new `op_id`).
    // - Adding new `op_id`s, closing an existing generic collection (Tier 1 -> CLOSED_BY_OPERATION),
    //   adding a new closed collection, and updating an existing op body with identical signature
    //   are all Tier 1 (`InstantCompatible`)!
    for (&code, old_name) in &active.app_reasons {
        match next.app_reasons.get(&code) {
            Some(new_name) if new_name == old_name => {}
            Some(new_name) => {
                return Err(SchemaError::UpgradeViolation(format!(
                    "permanent app_reason code {code} renamed `{old_name}` -> `{new_name}`"
                )));
            }
            None => {
                return Err(SchemaError::UpgradeViolation(format!(
                    "permanent app_reason code {code} (`{old_name}`) removed"
                )));
            }
        }
    }
    for (&op_id, old_op) in &active.operations {
        let Some(new_op) = next.operations.get(&op_id) else {
            return Err(SchemaError::UpgradeViolation(format!(
                "permanent op_id {op_id} (`{}`) removed; retire via refuse-always body instead",
                old_op.name
            )));
        };
        if old_op.params != new_op.params || old_op.partition_count != new_op.partition_count {
            return Err(SchemaError::UpgradeViolation(format!(
                "permanent op_id {op_id} (`{}`) changed parameter signature or partition_count; allocate a new op_id instead",
                old_op.name
            )));
        }
    }

    let mut fields_to_backfill = Vec::new();

    // Check topology invariants: changes to readers/through, eager<->lazy holding, or Exact3 order
    // MUST be classified as Tier 4 (IncompatibleNewFamily)!
    for (gname, old_topo) in &active.topology {
        let Some(new_topo) = next.topology.get(gname) else {
            incompatible_reasons.push(format!("topology removed for group `{gname}`"));
            continue;
        };
        if old_topo.by_root != new_topo.by_root
            || old_topo.root_collection != new_topo.root_collection
            || old_topo.through_parent != new_topo.through_parent
        {
            incompatible_reasons.push(format!(
                "group `{gname}` root or `through` authority changed"
            ));
        }
        if old_topo.collection_orders != new_topo.collection_orders {
            incompatible_reasons.push(format!(
                "group `{gname}` Exact3 declared collection `order` changed"
            ));
        }
        for (cname, old_lazy) in &old_topo.lazy_collections {
            if new_topo.lazy_collections.get(cname) != Some(old_lazy) {
                incompatible_reasons.push(format!(
                    "group `{gname}` collection `{cname}` lazy holding changed"
                ));
            }
        }
        for cname in new_topo.lazy_collections.keys() {
            if !old_topo.lazy_collections.contains_key(cname)
                && active
                    .schema
                    .groups
                    .get(gname)
                    .is_some_and(|g| g.collections.contains_key(cname))
            {
                incompatible_reasons.push(format!(
                    "existing collection `{cname}` in `{gname}` switched eager -> lazy"
                ));
            }
        }
        // New maintained fields on existing root collections require Tier 3 conditional backfill.
        for mf in &new_topo.maintained_fields {
            if !old_topo.maintained_fields.contains(mf) {
                fields_to_backfill.push((mf.root_collection.clone(), mf.root_field_number));
            }
        }
    }

    if !incompatible_reasons.is_empty() {
        return Ok(UpgradeTier::IncompatibleNewFamily {
            reasons: incompatible_reasons,
        });
    }

    // Check new server-only indexes (Tier 2).
    let old_idx: BTreeSet<&ServerIndexSpec> = active.server_indexes.iter().collect();
    let indexes_to_build: Vec<String> = next
        .server_indexes
        .iter()
        .filter(|idx| !old_idx.contains(idx))
        .map(|idx| idx.name.clone())
        .collect();

    if !fields_to_backfill.is_empty() {
        Ok(UpgradeTier::AdditiveWithServiceBackfill {
            fields_to_backfill,
            indexes_to_build,
        })
    } else if !indexes_to_build.is_empty() {
        Ok(UpgradeTier::PreparedServerOnly { indexes_to_build })
    } else {
        Ok(UpgradeTier::InstantCompatible)
    }
}

/// Enforce declared field bounds (`LLP 5000 §3.3`, `LLP 5000.007 D5`, `LLP 5000.008`) on a concrete [`Row`].
pub fn enforce_declared_bounds_on_row(
    manifest: &ReleaseManifest,
    collection: &str,
    row: &Row,
) -> Result<(), u8> {
    for (&num, val) in &row.fields {
        let Some(bounds) = manifest.field_bounds.get(&(collection.to_owned(), num)) else {
            continue;
        };
        match val {
            FieldValue::Int(v)
                if bounds.min_i64.is_some_and(|lo| *v < lo)
                    || bounds.max_i64.is_some_and(|hi| *v > hi) =>
            {
                return Err(snapback6_wire::reason::INVALID_FIELD);
            }
            FieldValue::Text(s) if bounds.max_len.is_some_and(|max| s.len() > max) => {
                return Err(snapback6_wire::reason::INVALID_FIELD);
            }
            FieldValue::Bytes(b) if bounds.max_len.is_some_and(|max| b.len() > max) => {
                return Err(snapback6_wire::reason::INVALID_FIELD);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Enforce declared field bounds (`LLP 5000 §3.3`, `LLP 5000.007 D5`) on an admitted operation.
pub fn enforce_declared_bounds(
    manifest: &ReleaseManifest,
    op: &Operation,
) -> Result<(), u8> {
    let collection = op.collection();
    let check_field = |num: u32, val: &FieldValue| -> Result<(), u8> {
        let Some(bounds) = manifest.field_bounds.get(&(collection.to_owned(), num)) else {
            return Ok(());
        };
        match val {
            FieldValue::Int(v)
                if bounds.min_i64.is_some_and(|lo| *v < lo)
                    || bounds.max_i64.is_some_and(|hi| *v > hi) =>
            {
                return Err(snapback6_wire::reason::INVALID_FIELD);
            }
            FieldValue::Text(s) if bounds.max_len.is_some_and(|max| s.len() > max) => {
                return Err(snapback6_wire::reason::INVALID_FIELD);
            }
            FieldValue::Bytes(b) if bounds.max_len.is_some_and(|max| b.len() > max) => {
                return Err(snapback6_wire::reason::INVALID_FIELD);
            }
            _ => {}
        }
        Ok(())
    };
    match op {
        Operation::Add { row, .. } | Operation::Put { row, .. } | Operation::PutIfAbsent { row, .. } => {
            for (&num, val) in &row.fields {
                check_field(num, val)?;
            }
        }
        Operation::Set { fields, .. } => {
            for (&num, val) in fields {
                check_field(num, val)?;
            }
        }
        Operation::Join { joins, .. } => {
            for (num, _, val) in joins {
                check_field(*num, val)?;
            }
        }
        Operation::Remove { .. } => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CollectionSpec, Convergence, FieldSpec, FieldType, GroupSpec, WriteAuthority};

    fn chat_release(release_id: u64, revision: u32) -> ReleaseManifest {
        let schema = Schema {
            family: 1,
            revision,
            enums: BTreeMap::new(),
            groups: BTreeMap::from([(
                "chats".into(),
                GroupSpec {
                    audience: Audience::Members,
                    write_authority: WriteAuthority::Readers,
                    collections: BTreeMap::from([
                        (
                            "conversations".into(),
                            CollectionSpec {
                                convergence: Convergence::None,
                                fields: vec![
                                    FieldSpec { number: 1, name: "title".into(), ty: FieldType::Text, join: None },
                                ],
                            },
                        ),
                        (
                            "messages".into(),
                            CollectionSpec {
                                convergence: Convergence::None,
                                fields: vec![
                                    FieldSpec { number: 1, name: "text".into(), ty: FieldType::Text, join: None },
                                    FieldSpec { number: 2, name: "made_at".into(), ty: FieldType::Int, join: None },
                                ],
                            },
                        ),
                    ]),
                },
            )]),
            read_functions: BTreeMap::new(),
        };
        ReleaseManifest {
            release_id,
            schema,
            rule_engine: RuleEngineKind::Declared,
            rule_image_digest: None,
            operations: BTreeMap::new(),
            app_reasons: BTreeMap::new(),
            topology: BTreeMap::from([(
                "chats".into(),
                GroupTopologySpec {
                    by_root: true,
                    root_collection: Some("conversations".into()),
                    through_parent: None,
                    collection_orders: BTreeMap::from([("messages".into(), vec![2])]),
                    lazy_collections: BTreeMap::from([(
                        "messages".into(),
                        LazyHoldingSpec {
                            hold_newest: 1,
                            max_unit_bytes: 256 * 1024,
                            max_rows: 100,
                        },
                    )]),
                    maintained_fields: vec![],
                },
            )]),
            field_bounds: BTreeMap::from([(
                ("messages".into(), 1),
                FieldBounds { min_i64: None, max_i64: None, max_len: Some(2000) },
            )]),
            server_indexes: vec![],
            retired_fields: BTreeMap::new(),
        }
    }

    #[test]
    fn four_tier_upgrade_classification_enforces_exact3_and_wire_boundaries() {
        let r1 = chat_release(1, 1);

        // Tier 1: additive nullable field + write-only bound tightening -> InstantCompatible
        let mut r2 = chat_release(2, 2);
        r2.schema.groups.get_mut("chats").unwrap().collections.get_mut("conversations").unwrap().fields.push(
            FieldSpec { number: 2, name: "subtitle".into(), ty: FieldType::Text, join: None },
        );
        r2.field_bounds.insert(("messages".into(), 1), FieldBounds { min_i64: None, max_i64: None, max_len: Some(1000) });
        assert_eq!(classify_upgrade(&r1, &r2).unwrap(), UpgradeTier::InstantCompatible);

        // Tier 2: server-only secondary index -> PreparedServerOnly
        let mut r3 = r2.clone();
        r3.release_id = 3;
        r3.schema.revision = 3;
        r3.server_indexes.push(ServerIndexSpec {
            name: "idx_msg_made_at".into(),
            collection: "messages".into(),
            field_numbers: vec![2],
        });
        assert_eq!(
            classify_upgrade(&r2, &r3).unwrap(),
            UpgradeTier::PreparedServerOnly { indexes_to_build: vec!["idx_msg_made_at".into()] }
        );

        // Tier 3: additive maintained field `latest` -> AdditiveWithServiceBackfill
        let mut r4 = r3.clone();
        r4.release_id = 4;
        r4.schema.revision = 4;
        r4.schema.groups.get_mut("chats").unwrap().collections.get_mut("conversations").unwrap().fields.push(
            FieldSpec { number: 3, name: "latest".into(), ty: FieldType::Int, join: None },
        );
        r4.topology.get_mut("chats").unwrap().maintained_fields.push(MaintainedFieldSpec {
            root_collection: "conversations".into(),
            root_field_number: 3,
            source_collection: "messages".into(),
            source_field_number: 2,
        });
        assert_eq!(
            classify_upgrade(&r3, &r4).unwrap(),
            UpgradeTier::AdditiveWithServiceBackfill {
                fields_to_backfill: vec![("conversations".into(), 3)],
                indexes_to_build: vec![],
            }
        );

        // Tier 4: changing `order` or switching eager -> lazy -> IncompatibleNewFamily!
        let mut r5 = r4.clone();
        r5.release_id = 5;
        r5.schema.revision = 5;
        r5.topology.get_mut("chats").unwrap().collection_orders.insert("messages".into(), vec![1, 2]);
        assert!(matches!(
            classify_upgrade(&r4, &r5).unwrap(),
            UpgradeTier::IncompatibleNewFamily { .. }
        ));
    }

    #[test]
    fn closed_form_release_validation_convergence_fence_and_tier1_closure_work() {
        use snapback6_wire::rules::{CallerPolicy, OpInstr, OpType, OpValue};

        let r1 = chat_release(1, 1);

        // Tier 1: closing existing `messages` collection by attaching a ClosedForm op!
        let edit_op = ClosedFormOp {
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
                    app_code: 100,
                },
                OpInstr::PushParam(1),
                OpInstr::WriteSet {
                    slot: 0,
                    field_numbers: vec![1],
                },
            ],
        };
        let mut r2 = chat_release(2, 2);
        r2.app_reasons.insert(100, "NO_SUCH_MESSAGE".into());
        r2.operations.insert(1, edit_op.clone());
        let r2 = r2.with_computed_rule_digest().unwrap();
        assert_eq!(classify_upgrade(&r1, &r2).unwrap(), UpgradeTier::InstantCompatible);
        assert!(r2.closed_collections().contains("messages"));

        // Tier 1: tightening op_id=1 body with identical signature + adding new permanent app_reason!
        let mut tightened = edit_op.clone();
        tightened.code = vec![
            OpInstr::PushParam(0),
            OpInstr::BindRow {
                slot: 0,
                partition_idx: 0,
                collection: "messages".into(),
            },
            OpInstr::RequireRow {
                slot: 0,
                app_code: 100,
            },
            OpInstr::PushParam(1),
            OpInstr::ByteLen,
            OpInstr::PushLit(OpValue::Int(0)),
            OpInstr::Gt,
            OpInstr::Require { app_code: 101 },
            OpInstr::PushParam(1),
            OpInstr::WriteSet {
                slot: 0,
                field_numbers: vec![1],
            },
        ];
        let mut r3 = r2.clone();
        r3.release_id = 3;
        r3.schema.revision = 3;
        r3.app_reasons.insert(101, "EMPTY_MESSAGE".into());
        r3.operations.insert(1, tightened);
        let r3 = r3.with_computed_rule_digest().unwrap();
        assert_eq!(classify_upgrade(&r2, &r3).unwrap(), UpgradeTier::InstantCompatible);

        // Removing permanent op_id or mutating its params MUST be rejected!
        let mut r_bad_sig = r3.clone();
        r_bad_sig.release_id = 4;
        r_bad_sig.operations.get_mut(&1).unwrap().params = vec![OpType::Text];
        r_bad_sig.operations.get_mut(&1).unwrap().code = vec![
            OpInstr::PushParam(0),
            OpInstr::BindRow {
                slot: 0,
                partition_idx: 0,
                collection: "messages".into(),
            },
            OpInstr::WriteRemove { slot: 0 },
        ];
        let r_bad_sig = r_bad_sig.with_computed_rule_digest().unwrap();
        assert!(classify_upgrade(&r3, &r_bad_sig).is_err());

        // Renaming permanent app_reason code MUST be rejected!
        let mut r_bad_reason = r3.clone();
        r_bad_reason.release_id = 4;
        r_bad_reason.app_reasons.insert(100, "RENAMED".into());
        assert!(classify_upgrade(&r3, &r_bad_reason).is_err());

        // Convergence fence: targeting a KeyOnlyMark collection MUST fail validate_release!
        let mut r_conv = r2.clone();
        r_conv
            .schema
            .groups
            .get_mut("chats")
            .unwrap()
            .collections
            .get_mut("messages")
            .unwrap()
            .convergence = Convergence::KeyOnlyMark;
        assert!(validate_release(&r_conv).is_err());
    }
}
