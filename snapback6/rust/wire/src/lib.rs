//! Snapback 6 canonical wire protocol, chain hashing, numbered-field rows, and
//! terminal refusals.
//!
//! This crate is `#![no_std]` (`alloc`) and `#![forbid(unsafe_code)]`, shared
//! identically by the Snapback 6 server, `snapback6-core`, `snapback6-online`,
//! `snapback6-exact`, and `snapback6-standalone`.

// @ref LLP 5000.002#d1-peer-adapter-crate-stack-and-separate-online-client — no_std protocol crate shared across Exact and standalone Rust
#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod codec;
pub mod row;
pub mod rules;
pub mod tier3_wire;

use alloc::string::String;
use alloc::vec::Vec;
use sha2::{Digest, Sha256};

pub type Installation = [u8; 16];
pub type Chain = [u8; 32];
pub type Salt = [u8; 8];
pub type Digest32 = [u8; 32];

pub const PROTOCOL_VERSION: u16 = 2;
pub const MAX_KEY_BYTES: usize = 128;
pub const MAX_COLLECTION_BYTES: usize = 64;
pub const MAX_OP_BYTES: usize = 16 * 1024;
pub const MAX_TEXT_BYTES: usize = 4096;

/// Limits enforced per incarnation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub run: u16,
    pub kept: u16,
    pub rows: u16,
    pub gone: u16,
    pub decided_cap: u16,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            run: 64,
            kept: 192,
            rows: 4096,
            gone: 1024,
            decided_cap: 512,
        }
    }
}

/// Client version metadata sent on registration and sync requests.
// @ref LLP 5000.005#d2-permanent-update_required-separated-queued-op-recovery-and-closedopen-enums-amending-llp-5000-6 — client advertises declared schema/protocol and build
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientVersion {
    pub protocol_version: u16,
    pub schema_family: u32,
    pub schema_revision: u32,
    pub app_build: u32,
}

impl Default for ClientVersion {
    fn default() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            schema_family: 1,
            schema_revision: 1,
            app_build: 1,
        }
    }
}

/// Structured force-update metadata accompanying `Refusal::UpdateRequired`.
// @ref LLP 5000.005#d2-permanent-update_required-separated-queued-op-recovery-and-closedopen-enums-amending-llp-5000-6 — version-1 reserved UPDATE_REQUIRED payload
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct UpdateRequiredInfo {
    pub min_protocol_version: u16,
    pub min_schema_family: u32,
    pub min_schema_revision: u32,
    pub min_app_build: u32,
    pub update_url: String,
    pub message: String,
}

/// Wire-level request refusal codes (permanent numeric tags).
// @ref LLP 5000.003#d3-o1-bounded-account-deletion-fence-resumable-cleanup-and-account_deleted-promise — AccountDeleted is a distinct terminal refusal
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WireRefusal {
    Unreadable,
    WrongPeer,
    WrongBase,
    Exhausted,
    TooMany,
    UpdateRequired(UpdateRequiredInfo),
    AccountDeleted,
    FamilyRetired { min_schema_family: u32 },
}

impl WireRefusal {
    pub fn tag(&self) -> u8 {
        match self {
            Self::Unreadable => 1,
            Self::WrongPeer => 2,
            Self::WrongBase => 3,
            Self::Exhausted => 4,
            Self::TooMany => 5,
            Self::UpdateRequired(_) => 6,
            Self::AccountDeleted => 7,
            Self::FamilyRetired { .. } => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseKind {
    Delta = 0,
    Gap = 1,
    Mismatch = 2,
    Whole = 3,
    Stale = 4,
}

impl ResponseKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Delta),
            1 => Some(Self::Gap),
            2 => Some(Self::Mismatch),
            3 => Some(Self::Whole),
            4 => Some(Self::Stale),
            _ => None,
        }
    }
}

/// Outcome verdict for one numbered action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Accepted { position: u64 },
    Refused { reason: u8, position: u64 },
}

/// Standard refusal reason codes for generic, convergent, and closed-form operations.
pub mod reason {
    pub const MALFORMED: u8 = 1;
    pub const MISSING: u8 = 2;
    pub const EXISTS: u8 = 3;
    pub const FULL: u8 = 4;
    pub const FORBIDDEN: u8 = 5;
    pub const FAMILY_RETIRED: u8 = 6;
    pub const CLOSED_BY_OPERATION: u8 = 7;
    pub const INVALID_FIELD: u8 = 8;
    pub const UNKNOWN_OP: u8 = 16;
    pub const BAD_OP_ARGS: u8 = 17;
    pub const ARITH_OVERFLOW: u8 = 18;
    pub const RULE_REFUSED: u8 = 19;
}

/// One numbered action submitted on the wire, carrying an 8-byte save salt.
// @ref LLP 5000#27-at-most-once — 8-byte salt distinguishes independent saves on copied stores
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmittedAction {
    pub salt: Salt,
    pub op_bytes: Vec<u8>,
}

/// A sync request sent from an installation to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncRequest {
    pub version: ClientVersion,
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub acknowledged: u64,
    pub first_number: u64,
    pub chain: Chain,
    pub actions: Vec<SubmittedAction>,
}

/// One row image (present or tombstone) in a response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowImage {
    pub collection: String,
    pub key: String,
    /// `Some(bytes)` when live; `None` when removed.
    pub value: Option<Vec<u8>>,
}

/// One decided action's outcome returned in a response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionOutcome {
    pub number: u64,
    pub verdict: Verdict,
}

/// A sync response carrying both current cut `position` (`C`) and contiguous
/// off-machine durable position `durable_position` (`D <= C`).
// @ref LLP 5000.005#d1-unified-off-machine-archive--live-snapshots-compliance-barriers-and-p9p11-amendments-amending-llp-5000-102--llp-5000000 — durable_position D on every reply
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncResponse {
    pub kind: ResponseKind,
    pub incarnation: u64,
    pub installation: Installation,
    pub base: u64,
    pub position: u64,
    pub durable_position: u64,
    pub frontier: u64,
    pub acknowledged: u64,
    pub chain: Chain,
    pub images: Vec<RowImage>,
    pub outcomes: Vec<ActionOutcome>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncReply {
    Response(SyncResponse),
    Refusal(WireRefusal),
}

/// Standard public editorial asset reference shape (fenced by `snapback6-schema`
/// to service-seat `everyone` partitions only).
// @ref LLP 5000.004#d3-editorial-assetref-fenced-strictly-to-service-seat-everyone-rows-amending-llp-5000-12 — content-addressed AssetRef
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AssetRef {
    pub sha256: Digest32,
    pub bytes: u64,
    pub content_type: String,
    pub path: String,
}

impl AssetRef {
    pub fn sha256_hex(&self) -> String {
        hex_encode(&self.sha256)
    }

    pub fn resolve_url(&self, cdn_base: &str) -> String {
        let base = cdn_base.trim_end_matches('/');
        let path = self.path.trim_start_matches('/');
        alloc::format!("{base}/{path}")
    }
}

/// Compute `chain(0)` for an installation and incarnation.
pub fn genesis_chain(installation: &Installation, incarnation: u64) -> Chain {
    let mut h = Sha256::new();
    h.update(b"numbered/2/chain");
    h.update(installation);
    h.update(incarnation.to_be_bytes());
    h.finalize().into()
}

/// Advance the chain by one salted action: `chain(n) = H(chain(n-1) || H("numbered/2/op" || salt || op_bytes))`.
// @ref LLP 5000#27-at-most-once — salt bound into per-action chain hash
pub fn next_chain(prev: &Chain, salt: &Salt, op_bytes: &[u8]) -> Chain {
    let mut op_hash = Sha256::new();
    op_hash.update(b"numbered/2/op");
    op_hash.update(salt);
    op_hash.update(op_bytes);
    let op_digest: [u8; 32] = op_hash.finalize().into();

    let mut h = Sha256::new();
    h.update(prev);
    h.update(op_digest);
    h.finalize().into()
}

pub fn sha256(bytes: &[u8]) -> Digest32 {
    Sha256::digest(bytes).into()
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = from_hex_digit(pair[0])?;
        let lo = from_hex_digit(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row::{FieldValue, JoinKind, Operation, Row};

    #[test]
    fn request_and_reply_round_trip() {
        let inst = [7u8; 16];
        let c0 = genesis_chain(&inst, 42);
        let op = Operation::PutIfAbsent {
            collection: "solved_puzzles".into(),
            key: "cat:100".into(),
            row: Row::new(),
        };
        let op_bytes = op.encode();
        let salt = [1, 2, 3, 4, 5, 6, 7, 8];
        let c1 = next_chain(&c0, &salt, &op_bytes);

        let req = SyncRequest {
            version: ClientVersion {
                protocol_version: PROTOCOL_VERSION,
                schema_family: 1,
                schema_revision: 3,
                app_build: 42,
            },
            incarnation: 42,
            installation: inst,
            base: 10,
            acknowledged: 0,
            first_number: 1,
            chain: c1,
            actions: alloc::vec![SubmittedAction { salt, op_bytes }],
        };
        let encoded = codec::encode_request(&req);
        let decoded = codec::decode_request(&encoded).expect("decode request");
        assert_eq!(req, decoded);

        let reply = SyncReply::Response(SyncResponse {
            kind: ResponseKind::Delta,
            incarnation: 42,
            installation: inst,
            base: 10,
            position: 11,
            durable_position: 10,
            frontier: 1,
            acknowledged: 0,
            chain: c1,
            images: alloc::vec![RowImage {
                collection: "solved_puzzles".into(),
                key: "cat:100".into(),
                value: Some(Row::new().encode()),
            }],
            outcomes: alloc::vec![ActionOutcome {
                number: 1,
                verdict: Verdict::Accepted { position: 11 },
            }],
        });
        let enc_reply = codec::encode_reply(&reply);
        let dec_reply = codec::decode_reply(&enc_reply).expect("decode reply");
        assert_eq!(reply, dec_reply);
    }

    #[test]
    fn update_required_and_account_deleted_round_trip() {
        let upd = SyncReply::Refusal(WireRefusal::UpdateRequired(UpdateRequiredInfo {
            min_protocol_version: 2,
            min_schema_family: 2,
            min_schema_revision: 1,
            min_app_build: 100,
            update_url: "https://apps.apple.com/wiggleroom".into(),
            message: "Please update Wiggle Room".into(),
        }));
        assert_eq!(
            codec::decode_reply(&codec::encode_reply(&upd)).unwrap(),
            upd
        );

        let del = SyncReply::Refusal(WireRefusal::AccountDeleted);
        assert_eq!(
            codec::decode_reply(&codec::encode_reply(&del)).unwrap(),
            del
        );
    }

    #[test]
    fn salt_distinguishes_copied_store_independent_saves() {
        let inst = [9u8; 16];
        let c0 = genesis_chain(&inst, 1);
        let op = Operation::Join {
            collection: "solved_dailies".into(),
            key: "2026-12-05".into(),
            joins: alloc::vec![(2, JoinKind::Min, FieldValue::Int(45_000))],
        }
        .encode();
        let a = next_chain(&c0, &[1; 8], &op);
        let b = next_chain(&c0, &[2; 8], &op);
        assert_ne!(a, b);
    }

    #[test]
    fn open_enum_unknown_variant_round_trips_verbatim() {
        let mut row = Row::new();
        row.set(1, FieldValue::Text("2026-12-05".into()));
        // Unknown future variant tag 99 with opaque payload bytes.
        row.set(
            2,
            FieldValue::Enum {
                tag: 99,
                payload: alloc::vec![0xde, 0xad, 0xbe, 0xef],
            },
        );
        let bytes = row.encode();
        let decoded = Row::decode(&bytes).expect("decode row");
        assert_eq!(row, decoded);
    }
}
