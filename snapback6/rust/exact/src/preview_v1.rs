//! Exact3 `LLP 1203.003` `port::v1_preview` adapter for Snapback 6.
//!
//! Translates Snapback 6's [`snapback6_core::port::Port`] directly onto Exact3's
//! source-bound preview collection port (`exact_collection_api::port::v1_preview`):
//! - Exact3's native `CollectionId = u32` and `SourceId = u32`
//! - Sequenced `Batch` commits (`seq == head + 1`, `Repeated` idempotency)
//! - Partition-unique shadow-prefix staging (`StageEdit::{Begin, MarkFullLoaded, Put, Remove, Publish, Abort}`)
//!   with multi-collection atomic `Publish` in one `Batch`
//! - Equal-position CAS (`SourceState::Advance { expected == next }`) and metadata/fill-only
//!   `SourceState::Keep` installs
//! - Lock-free shared-borrow `scan` (`ScanStop::{End, Limit, Hole}`) across sourced and
//!   sole-copy `[0]` local collections with `commit_stamp` single-image verification
//! - Zero SQLite, `#![forbid(unsafe_code)]`.

// @ref LLP 5000.002#d3-exact3-linking-seam-one-versioned-port-contract-two-packagings-joint-proposal-to-exact3 — binds directly onto Exact3 LLP 1203.003 port::v1_preview
use std::collections::{BTreeMap, BTreeSet};

use snapback6_core::port::{
    Batch, DriverRecordWrite, Port, PortError, PublishedUnitRows, RowWriteEntry, Snapshot,
};
use snapback6_wire::sha256;

/// Mirrors `exact_collection_api::port::v1_preview::PORT_ABI_PREVIEW_VERSION`.
pub const EXACT3_PORT_ABI_PREVIEW_VERSION: u32 = 1;

/// Mirrors `exact_collection_api::CollectionId` (`u32`).
pub type CollectionId = u32;
/// Mirrors `exact_collection_api::SourceId` (`u32`).
pub type SourceId = u32;
pub type RecordList = Vec<(Vec<u8>, Vec<u8>)>;
pub type ScanRows = Vec<(String, Vec<u8>)>;

/// Mirrors Exact3 `LLP 1203.004` D1's dual 256-bit SHA-256 schema identity handshake
/// (`logical_digest` independent of field declaration order vs. positional `storage_layout_digest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exact3SchemaHandshake {
    pub source: SourceId,
    pub logical_digest: [u8; 32],
    pub storage_layout_digest: [u8; 32],
    pub collections: BTreeMap<String, CollectionId>,
}

impl Exact3SchemaHandshake {
    /// Checks whether a peer/backend handshake matches both logical wire compatibility and
    /// positional local storage layout.
    pub fn check_peer(&self, peer: &Exact3SchemaHandshake) -> Result<(), PortError> {
        if self.source != peer.source {
            return Err(PortError::Corrupt(format!(
                "source mismatch: expected {}, got {}",
                self.source, peer.source
            )));
        }
        if self.logical_digest != peer.logical_digest {
            return Err(PortError::Corrupt(
                "Exact3 D1 logical_digest mismatch between host and Tier-3 driver".into(),
            ));
        }
        if self.storage_layout_digest != peer.storage_layout_digest {
            return Err(PortError::Corrupt(
                "Exact3 D1 storage_layout_digest mismatch (positional Row layout changed)".into(),
            ));
        }
        Ok(())
    }
}

/// Byte-framed transport abstraction for exercising Exact3's `SourcePort::dispatch_wire`
/// (`LLP 1203.004` D5 qualification mileage).
pub trait Exact3WireTransport {
    fn dispatch_wire(&mut self, request_bytes: &[u8]) -> Result<Vec<u8>, String>;
}

/// Deterministic non-zero `u32` collection id derived from a Snapback 6 collection name,
/// unless overridden by an explicit Exact3 descriptor manifest mapping.
pub fn default_collection_id(name: &str) -> CollectionId {
    let d = sha256(format!("exact3/collection/{name}").as_bytes());
    let raw = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
    if raw == 0 { 1 } else { raw }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exact3ScanStop {
    End,
    Limit,
    Hole,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exact3SourceState {
    Keep,
    Advance { expected: u64, next: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exact3StageEdit {
    Begin { stage_id: u64 },
    MarkFullLoaded { stage_id: u64 },
    Put { stage_id: u64, key: String, value: Vec<u8> },
    Remove { stage_id: u64, key: String },
    Publish { stage_id: u64 },
    Abort { stage_id: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exact3Cut {
    Low,
    High,
    At(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exact3Span {
    pub prefix: Vec<String>,
    pub lo: Exact3Cut,
    pub hi: Exact3Cut,
}

impl Exact3Span {
    pub fn full() -> Self {
        Self {
            prefix: Vec::new(),
            lo: Exact3Cut::Low,
            hi: Exact3Cut::High,
        }
    }

    pub fn partition_prefix(partition_key: impl Into<String>) -> Self {
        Self {
            prefix: vec![partition_key.into()],
            lo: Exact3Cut::Low,
            hi: Exact3Cut::High,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exact3DeltaEdit {
    MarkFullLoaded,
    MarkHole { span: Exact3Span },
    ReplacePage { ticket: u64, rows: Vec<(String, Vec<u8>)> },
    Put { key: String, value: Vec<u8> },
    Remove { key: String },
    Stage(Exact3StageEdit),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exact3Delta {
    pub collection: CollectionId,
    pub edit: Exact3DeltaEdit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exact3SequencedBatch {
    pub seq: u64,
    pub state: Exact3SourceState,
    pub deltas: Vec<Exact3Delta>,
    pub records: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Optional `[0]` sole-copy local-collection removals folded into the same atomic
    /// commit during offline-first local-to-synced handoff (`LLP 1203.003` D2/D4).
    pub local_removals: Vec<(CollectionId, Vec<String>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exact3ApplyReply {
    Accepted(u64),
    Repeated(u64),
}

/// Source-bound Rust binding mirroring Exact3's `exact_collection_api::port::v1_preview::Tier3SourcePort`.
pub trait Exact3PreviewPort {
    fn preview_abi_version(&self) -> u32 {
        EXACT3_PORT_ABI_PREVIEW_VERSION
    }
    fn commit_stamp(&self) -> u64;
    /// Returns `(head_seq, source_position)` from Exact3's `resume()`.
    fn resume(&self) -> Result<(u64, u64), String>;
    fn record(&self, name: &[u8]) -> Result<Option<Vec<u8>>, String>;
    fn records(&self, prefix: &[u8], limit: usize) -> Result<RecordList, String>;
    fn lookup(&self, collection: CollectionId, key: &str) -> Result<Option<Vec<u8>>, String>;
    fn scan_all(&self, collection: CollectionId) -> Result<(ScanRows, Exact3ScanStop), String>;
    fn open_stages(&self, collection: CollectionId) -> Result<Vec<u64>, String>;
    /// Begins a span-scoped page replacement ticket (`exact_collection_api::port::v1_preview::Tier3SourcePort::begin_page`).
    fn begin_page(&mut self, _collection: CollectionId, _span: &Exact3Span) -> Result<u64, String> {
        Ok(1)
    }
    /// Prefix-scoped scan for partition-prefixed collections (`prefix_len = 1`).
    fn scan_prefix(
        &self,
        collection: CollectionId,
        prefix: &str,
    ) -> Result<(ScanRows, Exact3ScanStop), String> {
        let (rows, stop) = self.scan_all(collection)?;
        let filtered = rows
            .into_iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .collect();
        Ok((filtered, stop))
    }
    fn apply_with_local(&mut self, batch: &Exact3SequencedBatch) -> Result<Exact3ApplyReply, String>;
}

/// Adapter exposing any Exact3 `LLP 1203.003` `port::v1_preview` host as a
/// [`snapback6_core::port::Port`].
pub struct Exact3PreviewAdapter<P: Exact3PreviewPort> {
    inner: P,
    collections: BTreeMap<String, CollectionId>,
    handshake: Option<Exact3SchemaHandshake>,
    marked_collections: BTreeSet<CollectionId>,
    next_seq: u64,
    source_pos: u64,
    next_stage_id: u64,
    active_stage: Option<(u64, BTreeSet<CollectionId>)>,
}

impl<P: Exact3PreviewPort> Exact3PreviewAdapter<P> {
    pub fn new(
        inner: P,
        collections: impl IntoIterator<Item = (String, CollectionId)>,
    ) -> Result<Self, PortError> {
        Self::new_with_handshake(inner, collections, None)
    }

    /// Constructs an adapter bound to an Exact3 `LLP 1203.004` D1 [`Exact3SchemaHandshake`],
    /// deriving the collection name-to-id map directly from the handshake.
    pub fn from_handshake(inner: P, handshake: Exact3SchemaHandshake) -> Result<Self, PortError> {
        let collections = handshake.collections.clone();
        Self::new_with_handshake(inner, collections, Some(handshake))
    }

    fn new_with_handshake(
        inner: P,
        collections: impl IntoIterator<Item = (String, CollectionId)>,
        handshake: Option<Exact3SchemaHandshake>,
    ) -> Result<Self, PortError> {
        if inner.preview_abi_version() != EXACT3_PORT_ABI_PREVIEW_VERSION {
            return Err(PortError::Corrupt(format!(
                "unsupported Exact3 port::v1_preview version {}",
                inner.preview_abi_version()
            )));
        }
        let (head_seq, source_pos) = inner.resume().map_err(PortError::Io)?;
        let collections: BTreeMap<String, CollectionId> = collections.into_iter().collect();
        let mut max_open_stage = 0u64;
        for &cid in collections.values() {
            if let Ok(stages) = inner.open_stages(cid) {
                for s in stages {
                    max_open_stage = max_open_stage.max(s);
                }
            }
        }
        Ok(Self {
            inner,
            collections,
            handshake,
            marked_collections: BTreeSet::new(),
            next_seq: head_seq + 1,
            source_pos,
            next_stage_id: max_open_stage + 1,
            active_stage: None,
        })
    }

    pub fn handshake(&self) -> Option<&Exact3SchemaHandshake> {
        self.handshake.as_ref()
    }

    pub fn register_collection(&mut self, name: impl Into<String>, id: CollectionId) {
        self.collections.insert(name.into(), id);
    }

    pub fn collection_id(&self, name: &str) -> CollectionId {
        self.collections
            .get(name)
            .copied()
            .unwrap_or_else(|| default_collection_id(name))
    }

    pub fn inner(&self) -> &P {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut P {
        &mut self.inner
    }

    pub fn into_inner(self) -> P {
        self.inner
    }

    /// Perform an atomic `[0]` sole-copy local-to-synced handoff batch (`LLP 1203.003` D2/D4):
    /// promotes/commits driver records and removes the adopted keys from the `[0]` local
    /// collection in one single sequenced `Batch`.
    pub fn atomic_local_handoff(
        &mut self,
        local_collection: CollectionId,
        keys_to_clear: Vec<String>,
        driver_records: Vec<(String, Option<Vec<u8>>)>,
    ) -> Result<(), PortError> {
        let batch = Exact3SequencedBatch {
            seq: self.next_seq,
            state: Exact3SourceState::Advance {
                expected: self.source_pos,
                next: self.source_pos,
            },
            deltas: Vec::new(),
            records: driver_records
                .into_iter()
                .map(|(k, v)| (k.into_bytes(), v))
                .collect(),
            local_removals: vec![(local_collection, keys_to_clear)],
        };
        self.inner.apply_with_local(&batch).map_err(PortError::Io)?;
        self.next_seq += 1;
        Ok(())
    }

    /// Phase-A Detach-First `<= 4,096 B` `SourceState::Keep` light batch (`LLP 5000.006 §3.2`):
    /// hides one detached partition's spans via `Mark(Hole)`, removes its root row from
    /// `AccountRoots`, and records a compact detached tombstone without advancing `C`.
    pub fn detach_partition_phase_a(
        &mut self,
        partition_key: &str,
        data_collections: &[CollectionId],
        account_roots_collection: Option<CollectionId>,
        root_id: Option<&str>,
    ) -> Result<(), PortError> {
        let mut deltas = Vec::with_capacity(data_collections.len() + 1);
        for &cid in data_collections {
            deltas.push(Exact3Delta {
                collection: cid,
                edit: Exact3DeltaEdit::MarkHole {
                    span: Exact3Span::partition_prefix(partition_key),
                },
            });
        }
        if let (Some(roots_cid), Some(rid)) = (account_roots_collection, root_id) {
            deltas.push(Exact3Delta {
                collection: roots_cid,
                edit: Exact3DeltaEdit::Remove {
                    key: rid.to_owned(),
                },
            });
        }
        let tombstone_key = format!("sb6/detached/{partition_key}");
        self.apply_sequenced(
            Exact3SourceState::Keep,
            deltas,
            vec![(tombstone_key, Some(b"1".to_vec()))],
        )
    }

    /// Span-scoped `begin_page` + `DeltaEdit::ReplacePage` publish (`LLP 5000.006 §1.1`).
    pub fn replace_unit_span(
        &mut self,
        collection: CollectionId,
        span: &Exact3Span,
        rows: Vec<(String, Vec<u8>)>,
        driver_records: Vec<(String, Option<Vec<u8>>)>,
    ) -> Result<(), PortError> {
        let ticket = self
            .inner
            .begin_page(collection, span)
            .map_err(PortError::Io)?;
        self.apply_sequenced(
            Exact3SourceState::Advance {
                expected: self.source_pos,
                next: self.source_pos,
            },
            vec![Exact3Delta {
                collection,
                edit: Exact3DeltaEdit::ReplacePage { ticket, rows },
            }],
            driver_records,
        )
    }

    /// Non-destructive read-time filter honoring offline membership `expires_at` (`LLP 5000.006 §3.1`):
    /// returns `true` iff the partition is still readable at `host_clock_now` (never destructively
    /// mutates `AccountRoots` offline, so NTP clock step-back reverses cleanly!).
    pub fn is_partition_readable_at(expires_at: Option<i64>, host_clock_now: i64) -> bool {
        expires_at.is_none_or(|exp| host_clock_now < exp)
    }

    fn apply_sequenced(
        &mut self,
        state: Exact3SourceState,
        deltas: Vec<Exact3Delta>,
        driver_records: Vec<(String, Option<Vec<u8>>)>,
    ) -> Result<(), PortError> {
        let batch = Exact3SequencedBatch {
            seq: self.next_seq,
            state: state.clone(),
            deltas,
            records: driver_records
                .into_iter()
                .map(|(k, v)| (k.into_bytes(), v))
                .collect(),
            local_removals: Vec::new(),
        };
        self.inner.apply_with_local(&batch).map_err(PortError::Io)?;
        self.next_seq += 1;
        if let Exact3SourceState::Advance { next, .. } = state {
            self.source_pos = next;
        }
        Ok(())
    }
}

pub struct Exact3PreviewSnap<'a, P: Exact3PreviewPort> {
    adapter: &'a Exact3PreviewAdapter<P>,
    pinned_stamp: u64,
}

impl<P: Exact3PreviewPort> Exact3PreviewSnap<'_, P> {
    fn verify_pinned(&self) -> Result<(), PortError> {
        let now = self.adapter.inner.commit_stamp();
        if now != self.pinned_stamp {
            return Err(PortError::Corrupt(format!(
                "commit_stamp advanced mid-snapshot ({} -> {})",
                self.pinned_stamp, now
            )));
        }
        Ok(())
    }
}

impl<P: Exact3PreviewPort> Snapshot for Exact3PreviewSnap<'_, P> {
    fn get_row(&self, collection: &str, key: &str) -> Result<Option<Vec<u8>>, PortError> {
        self.verify_pinned()?;
        let cid = self.adapter.collection_id(collection);
        let res = self.adapter.inner.lookup(cid, key).map_err(PortError::Io)?;
        self.verify_pinned()?;
        Ok(res)
    }

    fn scan_collection(&self, collection: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError> {
        self.verify_pinned()?;
        let cid = self.adapter.collection_id(collection);
        let (rows, stop) = self.adapter.inner.scan_all(cid).map_err(PortError::Io)?;
        self.verify_pinned()?;
        // Unfilled initial collection returns empty cleanly; real holes only matter once attached.
        if stop == Exact3ScanStop::Hole && rows.is_empty() && !self.adapter.marked_collections.contains(&cid) {
            return Ok(BTreeMap::new());
        }
        Ok(rows.into_iter().collect())
    }

    fn get_driver_record(&self, key: &str) -> Result<Option<Vec<u8>>, PortError> {
        self.verify_pinned()?;
        let res = self
            .adapter
            .inner
            .record(key.as_bytes())
            .map_err(PortError::Io)?;
        self.verify_pinned()?;
        Ok(res)
    }

    fn list_driver_records(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError> {
        self.verify_pinned()?;
        let items = self
            .adapter
            .inner
            .records(prefix.as_bytes(), 4096)
            .map_err(PortError::Io)?;
        self.verify_pinned()?;
        let mut out = BTreeMap::new();
        for (k, v) in items {
            let ks = String::from_utf8(k)
                .map_err(|_| PortError::Corrupt("non-UTF8 driver record key".into()))?;
            out.insert(ks, v);
        }
        Ok(out)
    }
}

impl<P: Exact3PreviewPort> Port for Exact3PreviewAdapter<P> {
    type Snap<'a>
        = Exact3PreviewSnap<'a, P>
    where
        Self: 'a;

    fn snapshot(&self) -> Result<Self::Snap<'_>, PortError> {
        Ok(Exact3PreviewSnap {
            adapter: self,
            pinned_stamp: self.inner.commit_stamp(),
        })
    }

    fn commit(&mut self, batch: Batch) -> Result<(), PortError> {
        if batch.replace_all_rows {
            // Atomic replacement via Exact3 LLP 1203.003 shadow-prefix staging:
            // Begin stage + MarkFullLoaded + Put all live rows + Publish all collections +
            // driver_records in ONE single atomic sequenced Batch!
            let stage_id = self.next_stage_id;
            self.next_stage_id += 1;

            let mut target_cids: BTreeSet<CollectionId> =
                self.collections.values().copied().collect();
            let mut by_cid: BTreeMap<CollectionId, Vec<(String, Vec<u8>)>> = BTreeMap::new();
            for (cname, key, val) in batch.row_writes {
                let cid = self.collection_id(&cname);
                target_cids.insert(cid);
                if let Some(bytes) = val {
                    by_cid.entry(cid).or_default().push((key, bytes));
                }
            }

            let mut deltas = Vec::new();
            for &cid in &target_cids {
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::Stage(Exact3StageEdit::Begin { stage_id }),
                });
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::Stage(Exact3StageEdit::MarkFullLoaded { stage_id }),
                });
                if let Some(rows) = by_cid.remove(&cid) {
                    for (key, value) in rows {
                        deltas.push(Exact3Delta {
                            collection: cid,
                            edit: Exact3DeltaEdit::Stage(Exact3StageEdit::Put {
                                stage_id,
                                key,
                                value,
                            }),
                        });
                    }
                }
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::Stage(Exact3StageEdit::Publish { stage_id }),
                });
            }

            let next_pos = self.source_pos + 1;
            self.apply_sequenced(
                Exact3SourceState::Advance {
                    expected: self.source_pos,
                    next: next_pos,
                },
                deltas,
                batch.driver_records,
            )?;
            self.marked_collections.extend(target_cids);
            return Ok(());
        }

        let mut deltas = Vec::new();
        let mut newly_marked = BTreeSet::new();
        for (cname, key, val) in batch.row_writes {
            let cid = self.collection_id(&cname);
            if !self.marked_collections.contains(&cid) && newly_marked.insert(cid) {
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::MarkFullLoaded,
                });
            }
            let edit = match val {
                Some(value) => Exact3DeltaEdit::Put { key, value },
                None => Exact3DeltaEdit::Remove { key },
            };
            deltas.push(Exact3Delta {
                collection: cid,
                edit,
            });
        }
        self.apply_sequenced(
            Exact3SourceState::Advance {
                expected: self.source_pos,
                next: self.source_pos,
            },
            deltas,
            batch.driver_records,
        )?;
        self.marked_collections.extend(newly_marked);
        Ok(())
    }

    fn stage_rows(&mut self, rows: Vec<(String, String, Vec<u8>)>) -> Result<(), PortError> {
        let stage_id = match &self.active_stage {
            Some((id, _)) => *id,
            None => {
                let id = self.next_stage_id;
                self.next_stage_id += 1;
                self.active_stage = Some((id, BTreeSet::new()));
                id
            }
        };
        let already_opened = self
            .active_stage
            .as_ref()
            .map(|(_, set)| set.clone())
            .unwrap_or_default();

        let mut newly_opened = BTreeSet::new();
        let mut deltas = Vec::new();
        for (cname, key, value) in rows {
            let cid = self.collection_id(&cname);
            if !already_opened.contains(&cid) && newly_opened.insert(cid) {
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::Stage(Exact3StageEdit::Begin { stage_id }),
                });
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::Stage(Exact3StageEdit::MarkFullLoaded { stage_id }),
                });
            }
            deltas.push(Exact3Delta {
                collection: cid,
                edit: Exact3DeltaEdit::Stage(Exact3StageEdit::Put {
                    stage_id,
                    key,
                    value,
                }),
            });
        }
        if deltas.is_empty() {
            return Ok(());
        }
        self.apply_sequenced(Exact3SourceState::Keep, deltas, Vec::new())?;
        if let Some((_, set)) = &mut self.active_stage {
            set.extend(newly_opened);
        }
        Ok(())
    }

    fn abort_staged(&mut self) -> Result<(), PortError> {
        let Some((stage_id, opened)) = self.active_stage.take() else {
            return Ok(());
        };
        let deltas = opened
            .into_iter()
            .map(|collection| Exact3Delta {
                collection,
                edit: Exact3DeltaEdit::Stage(Exact3StageEdit::Abort { stage_id }),
            })
            .collect();
        self.apply_sequenced(Exact3SourceState::Keep, deltas, Vec::new())
    }

    fn publish_staged(
        &mut self,
        driver_records: Vec<(String, Option<Vec<u8>>)>,
    ) -> Result<(), PortError> {
        let (stage_id, mut opened) = match self.active_stage.take() {
            Some(pair) => pair,
            None => {
                let id = self.next_stage_id;
                self.next_stage_id += 1;
                (id, BTreeSet::new())
            }
        };
        let mut deltas = Vec::new();
        for &cid in &opened {
            deltas.push(Exact3Delta {
                collection: cid,
                edit: Exact3DeltaEdit::Stage(Exact3StageEdit::Publish { stage_id }),
            });
        }
        for &cid in self.collections.values() {
            if opened.insert(cid) {
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::Stage(Exact3StageEdit::Begin { stage_id }),
                });
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::Stage(Exact3StageEdit::MarkFullLoaded { stage_id }),
                });
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::Stage(Exact3StageEdit::Publish { stage_id }),
                });
            }
        }
        self.apply_sequenced(
            Exact3SourceState::Advance {
                expected: self.source_pos,
                next: self.source_pos,
            },
            deltas,
            driver_records,
        )?;
        self.marked_collections.extend(opened);
        Ok(())
    }

    fn pre_phase_a_cleanup(
        &mut self,
        row_writes: Vec<RowWriteEntry>,
        driver_records: Vec<DriverRecordWrite>,
    ) -> Result<(), PortError> {
        if row_writes.is_empty() && driver_records.is_empty() {
            return Ok(());
        }
        let mut deltas = Vec::with_capacity(row_writes.len());
        for (cname, key, val) in row_writes {
            let cid = self.collection_id(&cname);
            let edit = match val {
                Some(value) => Exact3DeltaEdit::Put { key, value },
                None => Exact3DeltaEdit::Remove { key },
            };
            deltas.push(Exact3Delta {
                collection: cid,
                edit,
            });
        }
        self.apply_sequenced(Exact3SourceState::Keep, deltas, driver_records)
    }

    fn detach_partition_phase_a(
        &mut self,
        partition_canonical_key: &str,
        root_removal: Option<(String, String)>,
        driver_records: Vec<DriverRecordWrite>,
    ) -> Result<(), PortError> {
        let mut deltas = Vec::new();
        let eager_pfx = format!("eager:{partition_canonical_key}::");
        let seg_pfx = format!("seg:{partition_canonical_key}:");
        let matching_cids: Vec<CollectionId> = self
            .collections
            .iter()
            .filter(|(name, _)| name.starts_with(&eager_pfx) || name.starts_with(&seg_pfx))
            .map(|(_, &cid)| cid)
            .collect();
        if matching_cids.is_empty() {
            // Partition-prefixed multi-partition collection: mark the partition prefix Hole!
            let span = Exact3Span {
                prefix: vec![partition_canonical_key.to_owned()],
                lo: Exact3Cut::Low,
                hi: Exact3Cut::High,
            };
            for &cid in self.collections.values() {
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::MarkHole { span: span.clone() },
                });
            }
        } else {
            let span = Exact3Span::full();
            for cid in matching_cids {
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::MarkHole { span: span.clone() },
                });
            }
        }
        if let Some((root_coll, root_id)) = root_removal {
            let root_cid = self.collection_id(&root_coll);
            deltas.push(Exact3Delta {
                collection: root_cid,
                edit: Exact3DeltaEdit::Remove { key: root_id },
            });
        }
        // Strictly `SourceState::Keep`: C NEVER advances during Phase-A detach!
        self.apply_sequenced(Exact3SourceState::Keep, deltas, driver_records)
    }

    fn commit_phase_b(
        &mut self,
        _expected_cut: u64,
        next_cut: u64,
        published_unit_rows: Vec<PublishedUnitRows>,
        delta_writes: Vec<RowWriteEntry>,
        driver_records: Vec<DriverRecordWrite>,
    ) -> Result<(), PortError> {
        let mut deltas = Vec::new();
        let mut newly_marked = BTreeSet::new();
        for (_unit_key, rows) in published_unit_rows {
            let mut by_cid: BTreeMap<CollectionId, Vec<(String, Vec<u8>)>> = BTreeMap::new();
            for (cname, key, val) in rows {
                let cid = self.collection_id(&cname);
                by_cid.entry(cid).or_default().push((key, val));
            }
            for (cid, page_rows) in by_cid {
                let ticket = self
                    .inner
                    .begin_page(cid, &Exact3Span::full())
                    .map_err(PortError::Io)?;
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::ReplacePage {
                        ticket,
                        rows: page_rows,
                    },
                });
                newly_marked.insert(cid);
            }
        }
        for (cname, key, val) in delta_writes {
            let cid = self.collection_id(&cname);
            if !self.marked_collections.contains(&cid) && newly_marked.insert(cid) {
                deltas.push(Exact3Delta {
                    collection: cid,
                    edit: Exact3DeltaEdit::MarkFullLoaded,
                });
            }
            let edit = match val {
                Some(value) => Exact3DeltaEdit::Put { key, value },
                None => Exact3DeltaEdit::Remove { key },
            };
            deltas.push(Exact3Delta {
                collection: cid,
                edit,
            });
        }
        let target_pos = self.source_pos.max(next_cut);
        self.apply_sequenced(
            Exact3SourceState::Advance {
                expected: self.source_pos,
                next: target_pos,
            },
            deltas,
            driver_records,
        )?;
        self.source_pos = target_pos;
        self.marked_collections.extend(newly_marked);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapback6_core::SyncDriver;
    use snapback6_schema::{Audience, CollectionSpec, Convergence, GroupSpec, Schema, WriteAuthority};
    use snapback6_wire::row::{Operation, Row};
    use snapback6_wire::{ClientVersion, Limits};

    /// Shadow-slot faithful in-memory double of Exact3's `Engine::new_staged_with_local`
    /// (`LLP 1203.003` D1–D4) proving `Exact3PreviewAdapter` exercises sequenced batches,
    /// shadow-prefix staging, equal-position CAS, and local-to-synced atomic handoff.
    #[derive(Default)]
    struct ShadowSlotExact3Double {
        head_seq: u64,
        source_pos: u64,
        commit_stamp: u64,
        next_slot: u32,
        live_slot: BTreeMap<CollectionId, u32>,
        slots: BTreeMap<(CollectionId, u32), BTreeMap<String, Vec<u8>>>,
        open_stages: BTreeMap<(CollectionId, u64), u32>,
        local_rows: BTreeMap<(CollectionId, String), Vec<u8>>,
        records: BTreeMap<Vec<u8>, Vec<u8>>,
    }

    impl Exact3PreviewPort for ShadowSlotExact3Double {
        fn commit_stamp(&self) -> u64 {
            self.commit_stamp
        }

        fn resume(&self) -> Result<(u64, u64), String> {
            Ok((self.head_seq, self.source_pos))
        }

        fn record(&self, name: &[u8]) -> Result<Option<Vec<u8>>, String> {
            Ok(self.records.get(name).cloned())
        }

        fn records(&self, prefix: &[u8], limit: usize) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
            Ok(self
                .records
                .iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .take(limit)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect())
        }

        fn lookup(&self, collection: CollectionId, key: &str) -> Result<Option<Vec<u8>>, String> {
            let slot = self.live_slot.get(&collection).copied().unwrap_or(0);
            Ok(self
                .slots
                .get(&(collection, slot))
                .and_then(|m| m.get(key))
                .cloned())
        }

        fn scan_all(
            &self,
            collection: CollectionId,
        ) -> Result<(Vec<(String, Vec<u8>)>, Exact3ScanStop), String> {
            let slot = self.live_slot.get(&collection).copied().unwrap_or(0);
            let rows = self
                .slots
                .get(&(collection, slot))
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            Ok((rows, Exact3ScanStop::End))
        }

        fn open_stages(&self, collection: CollectionId) -> Result<Vec<u64>, String> {
            Ok(self
                .open_stages
                .keys()
                .filter(|(c, _)| *c == collection)
                .map(|(_, s)| *s)
                .collect())
        }

        fn apply_with_local(
            &mut self,
            batch: &Exact3SequencedBatch,
        ) -> Result<Exact3ApplyReply, String> {
            if batch.seq <= self.head_seq {
                return Ok(Exact3ApplyReply::Repeated(batch.seq));
            }
            if batch.seq != self.head_seq + 1 {
                return Err(format!(
                    "expected seq {}, got {}",
                    self.head_seq + 1,
                    batch.seq
                ));
            }
            if let Exact3SourceState::Advance { expected, next } = batch.state {
                if expected != self.source_pos {
                    return Err(format!(
                        "wrong source position: expected {expected}, have {}",
                        self.source_pos
                    ));
                }
                if next < expected {
                    return Err("source position cannot regress".into());
                }
                self.source_pos = next;
            }
            for delta in &batch.deltas {
                match &delta.edit {
                    Exact3DeltaEdit::MarkFullLoaded => {}
                    Exact3DeltaEdit::MarkHole { span } => {
                        let slot = self.live_slot.get(&delta.collection).copied().unwrap_or(0);
                        if let Some(m) = self.slots.get_mut(&(delta.collection, slot)) {
                            if let Some(pfx) = span.prefix.first() {
                                m.retain(|k, _| !k.starts_with(pfx));
                            } else {
                                m.clear();
                            }
                        }
                    }
                    Exact3DeltaEdit::ReplacePage { rows, .. } => {
                        let slot = self.live_slot.get(&delta.collection).copied().unwrap_or(0);
                        let m = self.slots.entry((delta.collection, slot)).or_default();
                        for (k, v) in rows {
                            m.insert(k.clone(), v.clone());
                        }
                    }
                    Exact3DeltaEdit::Put { key, value } => {
                        let slot = self.live_slot.get(&delta.collection).copied().unwrap_or(0);
                        self.slots
                            .entry((delta.collection, slot))
                            .or_default()
                            .insert(key.clone(), value.clone());
                    }
                    Exact3DeltaEdit::Remove { key } => {
                        let slot = self.live_slot.get(&delta.collection).copied().unwrap_or(0);
                        if let Some(m) = self.slots.get_mut(&(delta.collection, slot)) {
                            m.remove(key);
                        }
                    }
                    Exact3DeltaEdit::Stage(se) => match se {
                        Exact3StageEdit::Begin { stage_id } => {
                            self.next_slot += 1;
                            let slot = self.next_slot;
                            self.open_stages.insert((delta.collection, *stage_id), slot);
                            self.slots.insert((delta.collection, slot), BTreeMap::new());
                        }
                        Exact3StageEdit::MarkFullLoaded { .. } => {}
                        Exact3StageEdit::Put {
                            stage_id,
                            key,
                            value,
                        } => {
                            let slot = *self
                                .open_stages
                                .get(&(delta.collection, *stage_id))
                                .ok_or("unknown stage")?;
                            self.slots
                                .entry((delta.collection, slot))
                                .or_default()
                                .insert(key.clone(), value.clone());
                        }
                        Exact3StageEdit::Remove { stage_id, key } => {
                            let slot = *self
                                .open_stages
                                .get(&(delta.collection, *stage_id))
                                .ok_or("unknown stage")?;
                            if let Some(m) = self.slots.get_mut(&(delta.collection, slot)) {
                                m.remove(key);
                            }
                        }
                        Exact3StageEdit::Publish { stage_id } => {
                            let slot = self
                                .open_stages
                                .remove(&(delta.collection, *stage_id))
                                .ok_or("unknown stage")?;
                            self.live_slot.insert(delta.collection, slot);
                        }
                        Exact3StageEdit::Abort { stage_id } => {
                            let slot = self
                                .open_stages
                                .remove(&(delta.collection, *stage_id))
                                .ok_or("unknown stage")?;
                            self.slots.remove(&(delta.collection, slot));
                        }
                    },
                }
            }
            for (k, v) in &batch.records {
                match v {
                    Some(bytes) => {
                        self.records.insert(k.clone(), bytes.clone());
                    }
                    None => {
                        self.records.remove(k);
                    }
                }
            }
            for (cid, keys) in &batch.local_removals {
                for k in keys {
                    self.local_rows.remove(&(*cid, k.clone()));
                }
            }
            self.head_seq = batch.seq;
            self.commit_stamp += 1;
            Ok(Exact3ApplyReply::Accepted(batch.seq))
        }
    }

    #[test]
    fn preview_v1_adapter_stages_publishes_atomically_and_runs_sync_driver() {
        let solved_cid = 1u32;
        let local_cid = 2u32;
        let mut host = ShadowSlotExact3Double::default();
        host.local_rows
            .insert((local_cid, "cat:1".into()), Row::new().encode());

        let mut adapter =
            Exact3PreviewAdapter::new(host, [("solved_puzzles".into(), solved_cid)]).unwrap();

        // Stage row in a shadow slot: live reads MUST still see empty until Publish!
        adapter
            .stage_rows(vec![(
                "solved_puzzles".into(),
                "fox:1".into(),
                Row::new().encode(),
            )])
            .unwrap();
        assert!(adapter
            .snapshot()
            .unwrap()
            .scan_collection("solved_puzzles")
            .unwrap()
            .is_empty());

        // Atomic publish makes the shadow slot live and advances commit_stamp.
        adapter
            .publish_staged(vec![("meta/staged_ok".into(), Some(b"1".to_vec()))])
            .unwrap();
        assert_eq!(
            adapter
                .snapshot()
                .unwrap()
                .scan_collection("solved_puzzles")
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            adapter
                .snapshot()
                .unwrap()
                .get_driver_record("meta/staged_ok")
                .unwrap()
                .as_deref(),
            Some(b"1".as_slice())
        );

        // Atomic [0] local handoff removes local key and writes driver record in one sequenced Batch.
        adapter
            .atomic_local_handoff(
                local_cid,
                vec!["cat:1".into()],
                vec![("meta/handed_off".into(), Some(b"yes".to_vec()))],
            )
            .unwrap();
        assert!(adapter.inner().local_rows.is_empty());

        // SyncDriver runs end-to-end over Exact3PreviewAdapter with zero SQLite!
        let schema = Schema {
            family: 1,
            revision: 1,
            enums: BTreeMap::new(),
            groups: BTreeMap::from([(
                "progress".into(),
                GroupSpec {
                    audience: Audience::Account,
                    write_authority: WriteAuthority::Readers,
                    collections: BTreeMap::from([(
                        "solved_puzzles".into(),
                        CollectionSpec {
                            convergence: Convergence::KeyOnlyMark,
                            fields: vec![],
                        },
                    )]),
                },
            )]),
            read_functions: BTreeMap::new(),
        };
        let mut driver = SyncDriver::open_or_init(
            adapter,
            schema,
            Limits::default(),
            ClientVersion::default(),
            1,
            [3u8; 16],
            "acct:alice".into(),
        )
        .unwrap();
        driver
            .act(
                &Operation::PutIfAbsent {
                    collection: "solved_puzzles".into(),
                    key: "owl:9".into(),
                    row: Row::new(),
                },
                [4u8; 8],
            )
            .unwrap();
        let view = driver.view_collection("solved_puzzles").unwrap();
        assert!(view.contains_key("fox:1"));
        assert!(view.contains_key("owl:9"));
    }

    #[test]
    fn schema_handshake_detects_source_logical_and_storage_layout_drift() {
        let base = Exact3SchemaHandshake {
            source: 10,
            logical_digest: [0xAA; 32],
            storage_layout_digest: [0xBB; 32],
            collections: BTreeMap::from([("solved_puzzles".into(), 1)]),
        };
        assert!(base.check_peer(&base).is_ok());

        let mut wrong_source = base.clone();
        wrong_source.source = 11;
        assert!(base.check_peer(&wrong_source).is_err());

        let mut wrong_logical = base.clone();
        wrong_logical.logical_digest[0] ^= 1;
        assert!(base.check_peer(&wrong_logical).is_err());

        let mut wrong_storage = base.clone();
        wrong_storage.storage_layout_digest[0] ^= 1;
        assert!(base.check_peer(&wrong_storage).is_err());

        let adapter =
            Exact3PreviewAdapter::from_handshake(ShadowSlotExact3Double::default(), base.clone())
                .unwrap();
        assert_eq!(adapter.handshake(), Some(&base));
        assert_eq!(adapter.collection_id("solved_puzzles"), 1);
    }

    #[test]
    fn tier3_driver_over_exact3_preview_adapter_runs_replace_page_and_phase_a_mark_hole() {
        use snapback6_core::tier3_driver::{Tier3DriverLimits, Tier3SyncDriver, UnitCoverage};
        use snapback6_wire::tier3_wire::{
            DurabilityModeFlag, PartitionId, StagedPage, Tier3SyncReply, Tier3SyncResponse, UnitId,
        };

        let chat = PartitionId::Root {
            group: "chats".into(),
            root_id: "c1".into(),
        };
        let chat_u = UnitId::PartitionEager(chat.clone());
        let roots_coll = format!("{}::chats", UnitId::AccountRoots.canonical_key());
        let msgs_coll = format!("{}::messages", chat_u.canonical_key());

        let adapter = Exact3PreviewAdapter::new(
            ShadowSlotExact3Double::default(),
            [(roots_coll, 10u32), (msgs_coll, 11u32)],
        )
        .unwrap();
        let mut drv = Tier3SyncDriver::open_or_init(
            adapter,
            Tier3DriverLimits::default(),
            1,
            [5u8; 16],
            "bob",
            1,
            1,
        )
        .unwrap();

        let req = drv.prepare_request().unwrap();
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [5u8; 16],
                base: 0,
                position: 10,
                durable_position: 10,
                durability_mode: DurabilityModeFlag::SyncArchive,
                frontier: 0,
                chain: req.chain,
                attached_version: 1,
                attached_digest: req.attached_digest,
                outcomes: Vec::new(),
                directory_deltas: Vec::new(),
                detached_partitions: Vec::new(),
                unit_deltas: Vec::new(),
                staged_pages: vec![
                    StagedPage {
                        unit: UnitId::AccountRoots,
                        target_cut: 10,
                        page_index: 0,
                        total_pages: 1,
                        rows: vec![("chats".into(), "c1".into(), b"Alpha".to_vec())],
                        tombstones: Vec::new(),
                        next_cursor: None,
                        restart_required: false,
                        publish: true,
                    },
                    StagedPage {
                        unit: chat_u.clone(),
                        target_cut: 10,
                        page_index: 0,
                        total_pages: 1,
                        rows: vec![("messages".into(), "m1".into(), b"hello".to_vec())],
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
        assert_eq!(drv.port().inner().source_pos, 10);
        assert_eq!(drv.read_unit(&chat_u, &["messages"], 100).unwrap().rows.len(), 1);

        // Detach `c1`: Phase-A runs `Keep` + `MarkHole` + AccountRoots `Remove`, then Phase-B advances `source_pos` to 11!
        drv.install_reply(
            Tier3SyncReply::Ok(Tier3SyncResponse {
                incarnation: 1,
                installation: [5u8; 16],
                base: 10,
                position: 11,
                durable_position: 11,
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
            }),
            None,
        )
        .unwrap();
        assert_eq!(drv.port().inner().source_pos, 11);
        assert_eq!(
            drv.read_unit(&chat_u, &["messages"], 100).unwrap().coverage,
            UnitCoverage::NotAttached
        );
        assert!(drv.port().inner().scan_all(11).unwrap().0.is_empty());
        assert!(drv.port().inner().scan_all(10).unwrap().0.is_empty());
    }
}
