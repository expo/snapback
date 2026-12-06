//! Single validated schema-and-operation IR (`snapback6-schema`) for Snapback 6.
//!
//! Both Contract builds and pure-Rust schema builders validate through this exact
//! crate, and the Snapback 6 server runs [`validate`] and [`check_upgrade`] at
//! every release activation.

// @ref LLP 5000.002#d2-one-validated-schema-and-operation-ir-snapback6-schema-one-authoring-authority-per-app — sole admissibility checker
#![forbid(unsafe_code)]

pub mod releases;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use snapback6_wire::row::{FieldValue, JoinKind, Operation};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    pub family: u32,
    pub revision: u32,
    #[serde(default)]
    pub enums: BTreeMap<String, EnumSpec>,
    #[serde(default)]
    pub groups: BTreeMap<String, GroupSpec>,
    #[serde(default)]
    pub read_functions: BTreeMap<String, ReadFunctionSpec>,
}

/// Enum declaration: `closed` by default (Exact3 LLP 1209.000 D3).
// @ref LLP 5000.005#d2-permanent-update_required-separated-queued-op-recovery-and-closedopen-enums-amending-llp-5000-6 — closed by default, opt-in open
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumSpec {
    #[serde(default)]
    pub open: bool,
    /// Permanent variant tag -> variant name.
    pub variants: BTreeMap<u32, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Audience {
    Everyone,
    Account,
    Members,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WriteAuthority {
    Readers,
    ServiceOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSpec {
    pub audience: Audience,
    pub write_authority: WriteAuthority,
    pub collections: BTreeMap<String, CollectionSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldType {
    Int,
    Text,
    Bool,
    Bytes,
    Enum(String),
    /// Public editorial content-addressed asset reference (fenced to `Everyone` + `ServiceOnly`).
    AssetRef,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSpec {
    pub number: u32,
    pub name: String,
    pub ty: FieldType,
    /// Required on non-key fields of a `Convergent::FieldJoins` collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join: Option<JoinKind>,
}

/// Schema-checked convergence declaration for personal collections.
// @ref LLP 5000.004#d1-schema-declared-convergence-and-conditional-adoption-of-exact3-llp-1203002 — machine-checked convergent collection policy
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Convergence {
    /// Ordinary collection (generic writes or custom ops); excluded from adopt/KeepLocalCopy.
    None,
    /// Key-only canonical set-membership mark written strictly via `PutIfAbsent`.
    KeyOnlyMark,
    /// Every non-key field declares a pure semilattice join (`Min`, `Max`, `Or`, `And`),
    /// written strictly via lowered `Join` (closing generic `Set`/`Put`/`Remove` per LLP 1203.002 D3).
    FieldJoins,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionSpec {
    pub convergence: Convergence,
    pub fields: Vec<FieldSpec>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FunctionAudience {
    Public,
    Authenticated,
    Service,
}

/// §3.7 read-only snapshot function contract checked at activation.
// @ref LLP 5000.004#d2-hard-fenced-public-get-read-functions-amending-llp-5000-37 — declared reads list fenced at schema check and runtime
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFunctionSpec {
    pub audience: FunctionAudience,
    pub reads_groups: Vec<String>,
    pub params: BTreeMap<String, FieldType>,
    pub response_fields: BTreeMap<String, FieldType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaError {
    ZeroVersion,
    DuplicateFieldNumber { collection: String, number: u32 },
    ZeroFieldNumber { collection: String },
    UnknownEnum { collection: String, name: String },
    NonPersonalConvergent { group: String, collection: String },
    KeyOnlyMarkHasFields { collection: String },
    ConvergentFieldMissingJoin { collection: String, field: String },
    IncompatibleJoinType { collection: String, field: String, join: JoinKind },
    AssetRefOutsideEditorialEveryone { group: String, collection: String, field: String },
    PublicFunctionReadsNonEveryoneGroup { function: String, group: String },
    UnknownGroupInFunction { function: String, group: String },
    UpgradeViolation(String),
}

impl fmt::Display for SchemaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for SchemaError {}

/// Validate every structural, algebraic, disclosure, and asset invariant of a `Schema`.
pub fn validate(schema: &Schema) -> Result<(), SchemaError> {
    if schema.family == 0 || schema.revision == 0 {
        return Err(SchemaError::ZeroVersion);
    }

    for (group_name, group) in &schema.groups {
        for (coll_name, coll) in &group.collections {
            // Convergent collections are strictly personal (`Audience::Account`).
            if coll.convergence != Convergence::None && group.audience != Audience::Account {
                return Err(SchemaError::NonPersonalConvergent {
                    group: group_name.clone(),
                    collection: coll_name.clone(),
                });
            }
            if coll.convergence == Convergence::KeyOnlyMark && !coll.fields.is_empty() {
                return Err(SchemaError::KeyOnlyMarkHasFields {
                    collection: coll_name.clone(),
                });
            }

            let mut seen_nums = BTreeSet::new();
            for field in &coll.fields {
                if field.number == 0 {
                    return Err(SchemaError::ZeroFieldNumber {
                        collection: coll_name.clone(),
                    });
                }
                if !seen_nums.insert(field.number) {
                    return Err(SchemaError::DuplicateFieldNumber {
                        collection: coll_name.clone(),
                        number: field.number,
                    });
                }
                if let FieldType::Enum(ref ename) = field.ty
                    && !schema.enums.contains_key(ename)
                {
                    return Err(SchemaError::UnknownEnum {
                        collection: coll_name.clone(),
                        name: ename.clone(),
                    });
                }
                // @ref LLP 5000.004#d3-editorial-assetref-fenced-strictly-to-service-seat-everyone-rows-amending-llp-5000-12 — refuse AssetRef on user/member partitions
                if field.ty == FieldType::AssetRef
                    && !(group.audience == Audience::Everyone
                        && group.write_authority == WriteAuthority::ServiceOnly)
                {
                    return Err(SchemaError::AssetRefOutsideEditorialEveryone {
                        group: group_name.clone(),
                        collection: coll_name.clone(),
                        field: field.name.clone(),
                    });
                }

                if coll.convergence == Convergence::FieldJoins {
                    let Some(join) = field.join else {
                        return Err(SchemaError::ConvergentFieldMissingJoin {
                            collection: coll_name.clone(),
                            field: field.name.clone(),
                        });
                    };
                    let valid_pair = matches!(
                        (join, &field.ty),
                        (JoinKind::Min | JoinKind::Max, FieldType::Int)
                            | (JoinKind::Or | JoinKind::And, FieldType::Bool)
                    );
                    if !valid_pair {
                        return Err(SchemaError::IncompatibleJoinType {
                            collection: coll_name.clone(),
                            field: field.name.clone(),
                            join,
                        });
                    }
                }
            }
        }
    }

    // @ref LLP 5000.004#d2-hard-fenced-public-get-read-functions-amending-llp-5000-37 — public functions may read Everyone groups only
    for (fn_name, spec) in &schema.read_functions {
        for gname in &spec.reads_groups {
            let Some(group) = schema.groups.get(gname) else {
                return Err(SchemaError::UnknownGroupInFunction {
                    function: fn_name.clone(),
                    group: gname.clone(),
                });
            };
            if spec.audience == FunctionAudience::Public && group.audience != Audience::Everyone {
                return Err(SchemaError::PublicFunctionReadsNonEveryoneGroup {
                    function: fn_name.clone(),
                    group: gname.clone(),
                });
            }
        }
    }

    Ok(())
}

/// Check whether `next` is a compatible in-family upgrade over `active`.
/// If `next.family > active.family`, incompatible changes are permitted as a
/// new schema family (handled via `FAMILY_RETIRED` / `UPDATE_REQUIRED`).
// @ref LLP 5000.005#d2-permanent-update_required-separated-queued-op-recovery-and-closedopen-enums-amending-llp-5000-6 — closed enum & §3.7 function compatibility checks
pub fn check_upgrade(active: &Schema, next: &Schema) -> Result<(), SchemaError> {
    validate(active)?;
    validate(next)?;
    if next.family < active.family {
        return Err(SchemaError::UpgradeViolation(
            "schema family cannot decrease".into(),
        ));
    }
    if next.family > active.family {
        return Ok(());
    }
    if next.revision < active.revision {
        return Err(SchemaError::UpgradeViolation(
            "schema revision cannot decrease within the same family".into(),
        ));
    }

    // Check enum evolution: closed enums forbid adding OR removing variants.
    for (ename, old_enum) in &active.enums {
        let Some(new_enum) = next.enums.get(ename) else {
            return Err(SchemaError::UpgradeViolation(format!(
                "enum `{ename}` was removed in the same family"
            )));
        };
        for (&tag, old_name) in &old_enum.variants {
            if new_enum.variants.get(&tag) != Some(old_name) {
                return Err(SchemaError::UpgradeViolation(format!(
                    "enum `{ename}` variant {tag} (`{old_name}`) changed or removed"
                )));
            }
        }
        if !old_enum.open && new_enum.variants.len() > old_enum.variants.len() {
            return Err(SchemaError::UpgradeViolation(format!(
                "closed enum `{ename}` cannot add variants without a new schema family (LLP 1209.000 D3)"
            )));
        }
    }

    // Check groups, collections, permanent field numbers, and convergence stability.
    for (gname, old_group) in &active.groups {
        let Some(new_group) = next.groups.get(gname) else {
            return Err(SchemaError::UpgradeViolation(format!(
                "group `{gname}` removed in same family"
            )));
        };
        if new_group.audience != old_group.audience {
            return Err(SchemaError::UpgradeViolation(format!(
                "group `{gname}` audience changed"
            )));
        }
        for (cname, old_coll) in &old_group.collections {
            let Some(new_coll) = new_group.collections.get(cname) else {
                return Err(SchemaError::UpgradeViolation(format!(
                    "collection `{cname}` removed in same family"
                )));
            };
            if new_coll.convergence != old_coll.convergence {
                return Err(SchemaError::UpgradeViolation(format!(
                    "collection `{cname}` convergence mode changed"
                )));
            }
            for old_field in &old_coll.fields {
                let Some(new_field) = new_coll.fields.iter().find(|f| f.number == old_field.number)
                else {
                    return Err(SchemaError::UpgradeViolation(format!(
                        "field #{} (`{}`) removed from `{cname}`",
                        old_field.number, old_field.name
                    )));
                };
                if new_field.ty != old_field.ty || new_field.join != old_field.join {
                    return Err(SchemaError::UpgradeViolation(format!(
                        "field #{} (`{}`) changed type or join policy in `{cname}`",
                        old_field.number, old_field.name
                    )));
                }
            }
        }
    }

    // Check §3.7 function contracts: active params and response fields cannot vanish or retype.
    for (fname, old_fn) in &active.read_functions {
        let Some(new_fn) = next.read_functions.get(fname) else {
            return Err(SchemaError::UpgradeViolation(format!(
                "read function `{fname}` removed in same family"
            )));
        };
        if new_fn.audience != old_fn.audience {
            return Err(SchemaError::UpgradeViolation(format!(
                "read function `{fname}` audience changed"
            )));
        }
        for (pname, pty) in &old_fn.params {
            if new_fn.params.get(pname) != Some(pty) {
                return Err(SchemaError::UpgradeViolation(format!(
                    "read function `{fname}` param `{pname}` removed or retyped"
                )));
            }
        }
        for (rname, rty) in &old_fn.response_fields {
            if new_fn.response_fields.get(rname) != Some(rty) {
                return Err(SchemaError::UpgradeViolation(format!(
                    "read function `{fname}` response field `{rname}` removed or retyped"
                )));
            }
        }
    }

    Ok(())
}

impl Schema {
    pub fn find_collection(&self, name: &str) -> Option<(&str, &GroupSpec, &CollectionSpec)> {
        for (gname, group) in &self.groups {
            if let Some(coll) = group.collections.get(name) {
                return Some((gname.as_str(), group, coll));
            }
        }
        None
    }

    /// Enforce collection-level operation closure (including LLP 1203.002 D3:
    /// a `FieldJoins` or `KeyOnlyMark` convergent collection refuses arbitrary
    /// generic writes like `Set`/`Put`/`Remove`).
    pub fn admit_operation(&self, op: &Operation, is_service: bool) -> Result<(), u8> {
        let Some((_, group, coll)) = self.find_collection(op.collection()) else {
            return Err(snapback6_wire::reason::MALFORMED);
        };
        if group.write_authority == WriteAuthority::ServiceOnly && !is_service {
            return Err(snapback6_wire::reason::FORBIDDEN);
        }
        match coll.convergence {
            Convergence::KeyOnlyMark => match op {
                Operation::PutIfAbsent { row, .. } if row.fields.is_empty() => Ok(()),
                _ => Err(snapback6_wire::reason::CLOSED_BY_OPERATION),
            },
            Convergence::FieldJoins => match op {
                Operation::Join { joins, .. } => {
                    for (num, kind, val) in joins {
                        let Some(field) = coll.fields.iter().find(|f| f.number == *num) else {
                            return Err(snapback6_wire::reason::INVALID_FIELD);
                        };
                        if field.join != Some(*kind) {
                            return Err(snapback6_wire::reason::CLOSED_BY_OPERATION);
                        }
                        if !value_matches_type(val, &field.ty, self) {
                            return Err(snapback6_wire::reason::INVALID_FIELD);
                        }
                    }
                    Ok(())
                }
                _ => Err(snapback6_wire::reason::CLOSED_BY_OPERATION),
            },
            Convergence::None => match op {
                Operation::Add { row, .. } | Operation::Put { row, .. } => {
                    for (&num, val) in &row.fields {
                        if let Some(field) = coll.fields.iter().find(|f| f.number == num)
                            && !value_matches_type(val, &field.ty, self)
                        {
                            return Err(snapback6_wire::reason::INVALID_FIELD);
                        }
                    }
                    Ok(())
                }
                Operation::Set { fields, .. } => {
                    for (&num, val) in fields {
                        if let Some(field) = coll.fields.iter().find(|f| f.number == num)
                            && !value_matches_type(val, &field.ty, self)
                        {
                            return Err(snapback6_wire::reason::INVALID_FIELD);
                        }
                    }
                    Ok(())
                }
                Operation::Remove { .. } => Ok(()),
                Operation::PutIfAbsent { .. } | Operation::Join { .. } => {
                    Err(snapback6_wire::reason::CLOSED_BY_OPERATION)
                }
            },
        }
    }

    pub fn is_convergent_personal(&self, collection: &str) -> bool {
        self.find_collection(collection).is_some_and(|(_, g, c)| {
            g.audience == Audience::Account && c.convergence != Convergence::None
        })
    }

    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn from_json(json: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let schema: Self = serde_json::from_str(json)?;
        validate(&schema)?;
        Ok(schema)
    }
}

fn value_matches_type(val: &FieldValue, ty: &FieldType, schema: &Schema) -> bool {
    match (val, ty) {
        (FieldValue::Int(_), FieldType::Int)
        | (FieldValue::Text(_), FieldType::Text)
        | (FieldValue::Bool(_), FieldType::Bool)
        | (FieldValue::Bytes(_), FieldType::Bytes)
        | (FieldValue::Bytes(_), FieldType::AssetRef) => true,
        (FieldValue::Enum { tag, .. }, FieldType::Enum(name)) => {
            let Some(spec) = schema.enums.get(name) else {
                return false;
            };
            spec.open || spec.variants.contains_key(tag)
        }
        _ => false,
    }
}

/// Generate typed Rust handle constants and helper constructors from a validated `Schema`.
// @ref LLP 5000.002#d2-one-validated-schema-and-operation-ir-snapback6-schema-one-authoring-authority-per-app — Rust handle codegen from schema.json
pub fn codegen_rust(schema: &Schema) -> Result<String, SchemaError> {
    validate(schema)?;
    let mut out = String::new();
    out.push_str("// @generated by snapback6-schema from validated schema.json\n");
    out.push_str(&format!(
        "pub const SCHEMA_FAMILY: u32 = {};\npub const SCHEMA_REVISION: u32 = {};\n",
        schema.family, schema.revision
    ));
    for (ename, espec) in &schema.enums {
        out.push_str(&format!(
            "#[derive(Clone, Debug, PartialEq, Eq)]\npub enum {ename} {{\n"
        ));
        for (tag, vname) in &espec.variants {
            out.push_str(&format!("    {vname}, // tag {tag}\n"));
        }
        if espec.open {
            out.push_str("    Unknown { tag: u32, payload: Vec<u8> },\n");
        }
        out.push_str("}\n");
    }
    for (gname, group) in &schema.groups {
        out.push_str(&format!("pub mod group_{gname} {{\n"));
        for (cname, coll) in &group.collections {
            out.push_str(&format!("    pub const COLLECTION_{}: &str = \"{cname}\";\n", cname.to_ascii_uppercase()));
            for field in &coll.fields {
                out.push_str(&format!(
                    "    pub const FIELD_{}_{}: u32 = {};\n",
                    cname.to_ascii_uppercase(),
                    field.name.to_ascii_uppercase(),
                    field.number
                ));
            }
        }
        out.push_str("}\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wiggle_room_schema() -> Schema {
        let mut enums = BTreeMap::new();
        enums.insert(
            "PuzzleSize".into(),
            EnumSpec {
                open: false,
                variants: BTreeMap::from([(1, "Small".into()), (2, "Medium".into()), (3, "Large".into())]),
            },
        );
        enums.insert(
            "StoryTheme".into(),
            EnumSpec {
                open: true,
                variants: BTreeMap::from([(1, "Classic".into()), (2, "Seasonal".into())]),
            },
        );

        let mut groups = BTreeMap::new();
        groups.insert(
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
                        "player_stats".into(),
                        CollectionSpec {
                            convergence: Convergence::FieldJoins,
                            fields: vec![FieldSpec {
                                number: 1,
                                name: "best_streak".into(),
                                ty: FieldType::Int,
                                join: Some(JoinKind::Max),
                            }],
                        },
                    ),
                ]),
            },
        );
        groups.insert(
            "calendar".into(),
            GroupSpec {
                audience: Audience::Everyone,
                write_authority: WriteAuthority::ServiceOnly,
                collections: BTreeMap::from([(
                    "daily_puzzles".into(),
                    CollectionSpec {
                        convergence: Convergence::None,
                        fields: vec![
                            FieldSpec { number: 1, name: "picture".into(), ty: FieldType::AssetRef, join: None },
                            FieldSpec { number: 2, name: "min_build".into(), ty: FieldType::Int, join: None },
                            FieldSpec { number: 3, name: "seed".into(), ty: FieldType::Int, join: None },
                        ],
                    },
                )]),
            },
        );

        let mut read_functions = BTreeMap::new();
        read_functions.insert(
            "today".into(),
            ReadFunctionSpec {
                audience: FunctionAudience::Public,
                reads_groups: vec!["calendar".into()],
                params: BTreeMap::from([
                    ("day".into(), FieldType::Text),
                    ("build".into(), FieldType::Int),
                    ("lang".into(), FieldType::Text),
                ]),
                response_fields: BTreeMap::from([
                    ("day".into(), FieldType::Text),
                    ("seed".into(), FieldType::Int),
                    ("story".into(), FieldType::Text),
                ]),
                cache_control: Some("public, max-age=300, s-maxage=3600".into()),
            },
        );

        Schema {
            family: 1,
            revision: 1,
            enums,
            groups,
            read_functions,
        }
    }

    #[test]
    fn validates_wiggle_room_and_generates_rust() {
        let s = wiggle_room_schema();
        validate(&s).expect("valid schema");
        let generated = codegen_rust(&s).expect("codegen");
        assert!(generated.contains("Unknown { tag: u32, payload: Vec<u8> }"));
        assert!(generated.contains("FIELD_SOLVED_DAILIES_BEST_SOLVE_MS: u32 = 1"));
    }

    #[test]
    fn refuses_asset_ref_on_account_partition() {
        let mut s = wiggle_room_schema();
        s.groups.get_mut("progress").unwrap().collections.insert(
            "avatars".into(),
            CollectionSpec {
                convergence: Convergence::None,
                fields: vec![FieldSpec {
                    number: 1,
                    name: "photo".into(),
                    ty: FieldType::AssetRef,
                    join: None,
                }],
            },
        );
        assert!(matches!(
            validate(&s),
            Err(SchemaError::AssetRefOutsideEditorialEveryone { .. })
        ));
    }

    #[test]
    fn refuses_public_function_reading_account_group() {
        let mut s = wiggle_room_schema();
        s.read_functions
            .get_mut("today")
            .unwrap()
            .reads_groups
            .push("progress".into());
        assert!(matches!(
            validate(&s),
            Err(SchemaError::PublicFunctionReadsNonEveryoneGroup { .. })
        ));
    }

    #[test]
    fn closed_vs_open_enum_upgrade_rules() {
        let active = wiggle_room_schema();

        // Adding a variant to open enum `StoryTheme` in same family succeeds.
        let mut ok_next = active.clone();
        ok_next.revision = 2;
        ok_next
            .enums
            .get_mut("StoryTheme")
            .unwrap()
            .variants
            .insert(3, "Holiday".into());
        check_upgrade(&active, &ok_next).expect("open enum additive variant allowed");

        // Adding a variant to closed enum `PuzzleSize` in same family is refused.
        let mut bad_next = active.clone();
        bad_next.revision = 2;
        bad_next
            .enums
            .get_mut("PuzzleSize")
            .unwrap()
            .variants
            .insert(4, "Huge".into());
        assert!(matches!(
            check_upgrade(&active, &bad_next),
            Err(SchemaError::UpgradeViolation(_))
        ));

        // Bumping schema family admits the incompatible enum change.
        bad_next.family = 2;
        bad_next.revision = 1;
        check_upgrade(&active, &bad_next).expect("new family allowed");
    }

    #[test]
    fn convergent_collection_closes_generic_writes() {
        let s = wiggle_room_schema();
        let bad_set = Operation::Set {
            collection: "solved_dailies".into(),
            key: "2026-12-05".into(),
            fields: BTreeMap::from([(1, FieldValue::Int(10))]),
        };
        assert_eq!(
            s.admit_operation(&bad_set, false),
            Err(snapback6_wire::reason::CLOSED_BY_OPERATION)
        );
        let good_join = Operation::Join {
            collection: "solved_dailies".into(),
            key: "2026-12-05".into(),
            joins: vec![(1, JoinKind::Min, FieldValue::Int(42_000))],
        };
        assert_eq!(s.admit_operation(&good_join, false), Ok(()));
    }
}
