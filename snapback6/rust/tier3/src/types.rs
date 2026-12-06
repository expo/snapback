//! Core Tier-3 multi-partition types, units, membership ops, and canonical wire
//! serialization (`LLP 5000` §2–§3, `LLP 5000.000`).
//!
//! `#![forbid(unsafe_code)]`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use snapback6_wire::{Chain, Installation, Salt, Verdict};

/// Partition identity (`LLP 5000` §2.2–§2.3).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PartitionId {
    Everyone,
    Account(String),
    Root { group: String, root_id: String },
}

impl PartitionId {
    pub fn canonical_key(&self) -> String {
        match self {
            Self::Everyone => "everyone".into(),
            Self::Account(a) => format!("acct:{a}"),
            Self::Root { group, root_id } => format!("root:{group}:{root_id}"),
        }
    }

    pub fn parse_canonical(s: &str) -> Result<Self, String> {
        if s == "everyone" {
            return Ok(Self::Everyone);
        }
        if let Some(a) = s.strip_prefix("acct:") {
            return Ok(Self::Account(a.to_owned()));
        }
        if let Some(rest) = s.strip_prefix("root:")
            && let Some((g, r)) = rest.split_once(':')
        {
            return Ok(Self::Root {
                group: g.to_owned(),
                root_id: r.to_owned(),
            });
        }
        Err(format!("invalid canonical partition key `{s}`"))
    }
}

/// Unit held whole or not at all by a device (`LLP 5000.000` §1).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum UnitId {
    AccountRoots,
    PartitionEager(PartitionId),
    Segment {
        partition: PartitionId,
        collection: String,
        segment_index: u32,
    },
}

impl UnitId {
    pub fn canonical_key(&self) -> String {
        match self {
            Self::AccountRoots => "roots".into(),
            Self::PartitionEager(p) => format!("eager:{}", p.canonical_key()),
            Self::Segment {
                partition,
                collection,
                segment_index,
            } => format!("seg:{}:{collection}:{segment_index}", partition.canonical_key()),
        }
    }

    pub fn partition(&self) -> Option<&PartitionId> {
        match self {
            Self::AccountRoots => None,
            Self::PartitionEager(p) => Some(p),
            Self::Segment { partition, .. } => Some(partition),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Role {
    Owner,
    Member,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LazyCollectionConfig {
    /// Number of newest segments attached automatically when the partition attaches.
    pub hold_newest: u32,
    /// Maximum rows per segment before the server splits into a new active tail segment.
    pub segment_capacity: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3GroupSpec {
    pub name: String,
    pub by_root: bool,
    /// Optional parent group name for `through` membership inheritance (`LLP 5000` §2.3).
    pub through_parent: Option<String>,
    pub lazy_collections: BTreeMap<String, LazyCollectionConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3Schema {
    pub groups: BTreeMap<String, Tier3GroupSpec>,
}

/// One numbered Tier-3 action submitted by an installation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier3Action {
    RowWrite {
        partition: PartitionId,
        collection: String,
        key: String,
        value: Option<Vec<u8>>,
    },
    CreateRoot {
        group: String,
        root_id: String,
        parent_partition: Option<PartitionId>,
        root_value: Vec<u8>,
    },
    GrantMember {
        partition: PartitionId,
        target_account: String,
        role: Role,
        expires_at: Option<i64>,
    },
    RevokeMember {
        partition: PartitionId,
        target_account: String,
    },
    LeavePartition {
        partition: PartitionId,
    },
    DeleteRoot {
        partition: PartitionId,
    },
}

impl Tier3Action {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("Tier3Action serializes deterministically")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes).map_err(|e| e.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3SubmittedAction {
    pub salt: Salt,
    pub action: Tier3Action,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryDelta {
    pub dir_pos: u64,
    pub partition: PartitionId,
    pub attached: bool,
    pub role: Option<Role>,
    pub expires_at: Option<i64>,
    /// Newest segment indices to auto-attach for lazy collections in this partition.
    pub initial_units: Vec<UnitId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowDelta {
    pub collection: String,
    pub key: String,
    pub value: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitDelta {
    pub unit: UnitId,
    pub cut: u64,
    pub rows: Vec<RowDelta>,
}

/// One bounded staged page for attaching or replacing a unit (`LLP 5000.000` P3, P15).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedPage {
    pub unit: UnitId,
    pub target_cut: u64,
    pub page_index: u32,
    pub total_pages: u32,
    pub rows: Vec<(String, String, Vec<u8>)>,
    pub publish: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3Outcome {
    pub number: u64,
    pub accepted: bool,
    pub reason: u8,
    pub position: u64,
    pub chain: Chain,
}

impl Tier3Outcome {
    pub fn verdict(&self) -> Verdict {
        if self.accepted {
            Verdict::Accepted {
                position: self.position,
            }
        } else {
            Verdict::Refused {
                reason: self.reason,
                position: self.position,
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3SyncRequest {
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub first_number: u64,
    pub chain: Chain,
    pub attached_units: Vec<UnitId>,
    pub want_attach: Vec<UnitId>,
    pub want_release: Vec<UnitId>,
    /// Bounded rows per staged page (scaled down to 1 in small-history conformance search).
    pub page_rows_limit: usize,
    pub actions: Vec<Tier3SubmittedAction>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier3Refusal {
    WrongIncarnation { server_incarnation: u64 },
    WrongBase,
    CopiedStore {
        server_frontier: u64,
        server_chain: Chain,
        matched_verdicts: Vec<Tier3Outcome>,
    },
    Unauthorized,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier3SyncResponse {
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub position: u64,
    pub durable_position: u64,
    pub frontier: u64,
    pub chain: Chain,
    pub outcomes: Vec<Tier3Outcome>,
    pub directory_deltas: Vec<DirectoryDelta>,
    pub detached_partitions: Vec<PartitionId>,
    pub unit_deltas: Vec<UnitDelta>,
    pub staged_pages: Vec<StagedPage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier3SyncReply {
    Ok(Tier3SyncResponse),
    Refused(Tier3Refusal),
}

impl Tier3SyncReply {
    /// Canonical deterministic byte encoding used for byte-for-byte Reference vs SQLite
    /// equivalence (`LLP 5000` §8.2) and disclosure non-interference (`LLP 5000` §8.4).
    pub fn encode_canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("Tier3SyncReply serializes deterministically")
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
