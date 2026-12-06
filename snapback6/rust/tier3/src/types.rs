//! Core Tier-3 multi-partition types, units, schema topology, immutable stamp snapshots,
//! and canonical `#![no_std]` binary wire re-exports (`LLP 5000` §2–§3, `LLP 5000.000`,
//! `LLP 5000.006`, `LLP 5000.007 D1`).
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000.007#d1-unified-reference-first-tier-3-engine--canonical-binary-wire — re-exports canonical binary Tier-3 wire types
use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
pub use snapback6_wire::tier3_wire::{
    DirectoryDelta, DurabilityModeFlag, PartitionId, Role, RowDelta, StagedPage, Tier3Action,
    Tier3Outcome, Tier3Refusal, Tier3SubmittedAction, Tier3SyncReply, Tier3SyncRequest,
    Tier3SyncResponse, TransferCursor, TransferPhase, UnitDelta, UnitId, attached_units_digest,
    decode_tier3_reply, decode_tier3_request, encode_tier3_reply, encode_tier3_request,
};

/// Default server-enforced serialized byte ceiling per unit (`LLP 5000.006 §2.1`).
pub const DEFAULT_MAX_UNIT_BYTES: usize = 256 * 1024;
/// Default whole-reply byte budget (`LLP 5000.006 §2.1`).
pub const DEFAULT_MAX_REPLY_BYTES: u32 = 1_048_576;

/// Canonical binary encoding extension for byte-for-byte Reference vs. SQLite parity
/// (`LLP 5000 §8.2`) and disclosure non-interference (`LLP 5000 §8.4`).
pub trait CanonicalTier3Wire {
    fn encode_canonical(&self) -> Vec<u8>;
}

impl CanonicalTier3Wire for Tier3SyncReply {
    fn encode_canonical(&self) -> Vec<u8> {
        encode_tier3_reply(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LazyCollectionConfig {
    /// Number of newest segments attached automatically when the partition attaches.
    pub hold_newest: u32,
    /// Maximum rows per segment before sealing and opening a new append-only tail segment.
    pub segment_capacity: usize,
    /// Server-enforced serialized byte cap per segment (`LLP 5000.006 §2.1`).
    #[serde(default = "default_max_unit_bytes")]
    pub max_unit_bytes: usize,
}

fn default_max_unit_bytes() -> usize {
    DEFAULT_MAX_UNIT_BYTES
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintainedRootField {
    pub root_field_number: u32,
    pub source_collection: String,
    pub source_field_number: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3GroupSpec {
    pub name: String,
    pub by_root: bool,
    /// Optional parent group name for `through` membership inheritance (`LLP 5000` §2.3).
    pub through_parent: Option<String>,
    pub lazy_collections: BTreeMap<String, LazyCollectionConfig>,
    /// Optional server-maintained monotonic `MAX` field on the group's root row (e.g. `latest`).
    #[serde(default)]
    pub maintained_root_fields: Vec<MaintainedRootField>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3Schema {
    pub groups: BTreeMap<String, Tier3GroupSpec>,
    /// Optional validated `snapback6-schema` release manifest for convergent ops & field bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<snapback6_schema::releases::ReleaseManifest>,
}

/// Immutable position-tagged stamp & membership snapshot published atomically by the
/// SQLite writer actor after every commit (`LLP 5000.007 D3.1–D3.2`).
///
/// Consumed off the writer thread by:
/// - `SQLITE_OPEN_READ_ONLY` WAL sync-reply readers (zero P7 tear!),
/// - the off-writer `through`-aware `<= 4 KiB` hint broker, and
/// - stateless ephemeral `/v1/presence` authorization checks.
#[derive(Clone, Debug, Default)]
pub struct StampsSnapshot {
    pub incarnation: u64,
    pub position: u64,
    pub durable_position: u64,
    pub durability_mode: DurabilityModeFlag,
    pub unit_stamp: HashMap<UnitId, u64>,
    pub account_dir_stamp: HashMap<String, u64>,
    pub partition_auth_stamp: HashMap<PartitionId, u64>,
    pub root_stamp: HashMap<PartitionId, u64>,
    pub partitions: HashMap<PartitionId, SnapshotPartitionMeta>,
    pub through_children: HashMap<PartitionId, BTreeSet<PartitionId>>,
    pub memberships_by_account: HashMap<String, HashMap<PartitionId, SnapshotMembership>>,
    pub members_by_partition: HashMap<PartitionId, BTreeMap<String, SnapshotMembership>>,
    pub active_segments: HashMap<(PartitionId, String), u32>,
}

#[derive(Clone, Debug)]
pub struct SnapshotPartitionMeta {
    pub parent: Option<PartitionId>,
    pub deleted_at_pos: Option<u64>,
    pub order_key: i64,
}

#[derive(Clone, Copy, Debug)]
pub struct SnapshotMembership {
    pub role: Role,
    pub expires_at: Option<i64>,
}

impl StampsSnapshot {
    /// Checks whether `account_id` can read `partition` at `now_ms`, resolving `through`
    /// parent inheritance in O(depth) with zero SQLite queries.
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

    /// Returns all accounts currently authorized to read `partition` (walking `through` ancestors)
    /// for off-writer hint wakeup routing (`LLP 5000.007 D3.2`).
    pub fn readers_for_partition(&self, partition: &PartitionId, now_ms: i64) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        match partition {
            PartitionId::Everyone => {}
            PartitionId::Account(a) => {
                out.insert(a.clone());
            }
            PartitionId::Root { .. } => {
                let mut cur = Some(partition);
                while let Some(p) = cur {
                    let Some(meta) = self.partitions.get(p) else {
                        break;
                    };
                    if meta.deleted_at_pos.is_some() {
                        return BTreeSet::new();
                    }
                    if let Some(members) = self.members_by_partition.get(p) {
                        for (acct, m) in members {
                            if m.expires_at.is_none_or(|exp| now_ms < exp) {
                                out.insert(acct.clone());
                            }
                        }
                    }
                    cur = meta.parent.as_ref();
                }
            }
        }
        out
    }

    /// Returns the effective partition & all `through` descendants touched when `partition`
    /// changes membership/deletion.
    pub fn expand_through_descendants(&self, partition: &PartitionId) -> Vec<PartitionId> {
        let mut out = vec![partition.clone()];
        let mut idx = 0;
        while idx < out.len() {
            let p = out[idx].clone();
            if let Some(children) = self.through_children.get(&p) {
                for ch in children {
                    if !out.contains(ch) {
                        out.push(ch.clone());
                    }
                }
            }
            idx += 1;
        }
        out
    }
}

/// Seeded faults used strictly to prove the conformance oracle refuses broken implementations
/// (`LLP 5000.000` §8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SeededFault {
    #[default]
    None,
    /// P7 violation: return a unit whose rows come from a different cut than `position`.
    P7TwoCutsTear,
    /// P12 violation: omit detaching a partition whose membership was just revoked.
    P12DelayDetach,
    /// P13 violation: reuse the same incarnation across a server restore.
    P13ReuseIncarnation,
}
