//! Narrow, protocol-agnostic storage port (`Port`) and deterministic `MemoryPort`
//! / `FaultPort` doubles.
//!
//! Both `snapback6-exact` (binding to Exact3's versioned collection port) and
//! `snapback6-standalone` (binding to a standalone SQLite store) implement this
//! exact trait as **peer adapters** — never stacked on top of one another.

// @ref LLP 5000.002#d1-peer-adapter-crate-stack-and-separate-online-client — peer Port trait with staged publication and pinned read
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortError {
    Io(String),
    FaultInjected(&'static str),
    Corrupt(String),
}

impl std::fmt::Display for PortError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for PortError {}

/// One atomic commit batch applied all-or-nothing by the underlying store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    /// Confirmed row updates `(collection, key) -> Some(bytes) | None`.
    pub row_writes: Vec<(String, String, Option<Vec<u8>>)>,
    /// Clear all confirmed rows before applying `row_writes` (used on `Whole` reply or restore).
    pub replace_all_rows: bool,
    /// Opaque driver-owned metadata records `name -> Some(bytes) | None`.
    pub driver_records: Vec<(String, Option<Vec<u8>>)>,
}

/// Pinned immutable read snapshot across multiple reads (LLP 5000 §12 item 1).
pub trait Snapshot {
    fn get_row(&self, collection: &str, key: &str) -> Result<Option<Vec<u8>>, PortError>;
    fn scan_collection(&self, collection: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError>;
    fn get_driver_record(&self, key: &str) -> Result<Option<Vec<u8>>, PortError>;
    fn list_driver_records(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError>;
}

/// Storage port owned by the host (`snapback6-exact` or `snapback6-standalone`).
/// Supports staged versions published by one atomic flip (LLP 5000 §12 item 1).
pub trait Port {
    type Snap<'a>: Snapshot
    where
        Self: 'a;

    fn snapshot(&self) -> Result<Self::Snap<'_>, PortError>;
    fn commit(&mut self, batch: Batch) -> Result<(), PortError>;

    /// Stage rows into an unpublished version (invisible to reads until flipped).
    fn stage_rows(&mut self, rows: Vec<(String, String, Vec<u8>)>) -> Result<(), PortError>;
    /// Discard any unpublished staged version.
    fn abort_staged(&mut self) -> Result<(), PortError>;
    /// Publish the staged version and driver metadata in one atomic flip batch.
    fn publish_staged(&mut self, driver_records: Vec<(String, Option<Vec<u8>>)>)
    -> Result<(), PortError>;
}

/// Deterministic in-memory `Port` for tests and simulation.
#[derive(Clone, Debug, Default)]
pub struct MemoryPort {
    rows: BTreeMap<(String, String), Vec<u8>>,
    records: BTreeMap<String, Vec<u8>>,
    staged: Option<BTreeMap<(String, String), Vec<u8>>>,
    /// If set, the Nth `commit` fails with `FaultInjected` without mutating state.
    pub fail_commit_on: Option<usize>,
    pub commits: usize,
}

impl MemoryPort {
    pub fn new() -> Self {
        Self::default()
    }
}

pub struct MemorySnap<'a> {
    rows: &'a BTreeMap<(String, String), Vec<u8>>,
    records: &'a BTreeMap<String, Vec<u8>>,
}

impl Snapshot for MemorySnap<'_> {
    fn get_row(&self, collection: &str, key: &str) -> Result<Option<Vec<u8>>, PortError> {
        Ok(self.rows.get(&(collection.into(), key.into())).cloned())
    }

    fn scan_collection(&self, collection: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError> {
        let mut out = BTreeMap::new();
        for ((c, k), v) in self.rows {
            if c == collection {
                out.insert(k.clone(), v.clone());
            }
        }
        Ok(out)
    }

    fn get_driver_record(&self, key: &str) -> Result<Option<Vec<u8>>, PortError> {
        Ok(self.records.get(key).cloned())
    }

    fn list_driver_records(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError> {
        let mut out = BTreeMap::new();
        for (k, v) in self.records {
            if k.starts_with(prefix) {
                out.insert(k.clone(), v.clone());
            }
        }
        Ok(out)
    }
}

impl Port for MemoryPort {
    type Snap<'a> = MemorySnap<'a>;

    fn snapshot(&self) -> Result<Self::Snap<'_>, PortError> {
        Ok(MemorySnap {
            rows: &self.rows,
            records: &self.records,
        })
    }

    fn commit(&mut self, batch: Batch) -> Result<(), PortError> {
        let next_n = self.commits + 1;
        if self.fail_commit_on == Some(next_n) {
            self.fail_commit_on = None;
            return Err(PortError::FaultInjected("simulated power cut before commit"));
        }
        self.commits = next_n;
        if batch.replace_all_rows {
            self.rows.clear();
        }
        for (c, k, v) in batch.row_writes {
            match v {
                Some(bytes) => {
                    self.rows.insert((c, k), bytes);
                }
                None => {
                    self.rows.remove(&(c, k));
                }
            }
        }
        for (k, v) in batch.driver_records {
            match v {
                Some(bytes) => {
                    self.records.insert(k, bytes);
                }
                None => {
                    self.records.remove(&k);
                }
            }
        }
        Ok(())
    }

    fn stage_rows(&mut self, rows: Vec<(String, String, Vec<u8>)>) -> Result<(), PortError> {
        let map = self.staged.get_or_insert_with(BTreeMap::new);
        for (c, k, v) in rows {
            map.insert((c, k), v);
        }
        Ok(())
    }

    fn abort_staged(&mut self) -> Result<(), PortError> {
        self.staged = None;
        Ok(())
    }

    fn publish_staged(
        &mut self,
        driver_records: Vec<(String, Option<Vec<u8>>)>,
    ) -> Result<(), PortError> {
        let staged = self.staged.take().unwrap_or_default();
        self.rows = staged;
        for (k, v) in driver_records {
            match v {
                Some(bytes) => {
                    self.records.insert(k, bytes);
                }
                None => {
                    self.records.remove(&k);
                }
            }
        }
        Ok(())
    }
}
