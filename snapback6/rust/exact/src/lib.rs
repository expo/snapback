//! Peer Exact3 adapter (`snapback6-exact`) for pure-Rust Exact games and apps.
//!
//! Architectural invariants (LLP 5000.002 D1, D3, D4):
//! - **Zero second database / zero SQLite linked:** synced rows live strictly in
//!   Exact3's byte store and window via [`ExactPortAbiV1`], never in a Snapback-owned
//!   database.
//! - **One versioned port ABI in two packagings:** pure-Rust Exact apps link
//!   `snapback6-exact` statically over [`ExactPortAbiV1`]; TS-only Exact apps can
//!   wrap this same trait behind a thin C-ABI/Wasm shim without duplicating core logic.
//! - **Non-collection `SnapbackDataSource`:** bridges ONLY non-collection reads
//!   (Tier-1 public reads like `today`, auth state, terminal sync notices) beside
//!   `exactSurface("world")`, stepping strictly on explicit host poll boundaries
//!   with zero re-entrant callbacks outside runner answers.

// @ref LLP 5000.002#d3-exact3-linking-seam-one-versioned-port-contract-two-packagings-joint-proposal-to-exact3 — versioned public port ABI with zero SQLite
#![forbid(unsafe_code)]

pub mod cqrs;
pub mod preview_v1;
pub mod typed_row;

use std::collections::BTreeMap;

use snapback6_core::port::{Batch, Port, PortError, Snapshot};
use snapback6_core::{DriverError, InstallOutcome, SyncDriver, TerminalState};
use snapback6_schema::Schema;
use snapback6_wire::{ClientVersion, Installation, Limits, SyncReply, SyncRequest};

pub const EXACT_PORT_ABI_VERSION: u32 = 1;

/// Versioned narrow port interface matching LLP 5000 §12 items 1–4 and
/// Exact3 LLP 1209.000 D2. Exact3 exposes this interface (statically as a safe
/// Rust crate for Rust games, or via C-ABI/Wasm for prebuilt TS packages).
pub trait ExactPortAbiV1 {
    fn abi_version(&self) -> u32 {
        EXACT_PORT_ABI_VERSION
    }
    fn pinned_get_row(&self, collection: &str, key: &str) -> Result<Option<Vec<u8>>, String>;
    fn pinned_scan_collection(&self, collection: &str) -> Result<BTreeMap<String, Vec<u8>>, String>;
    fn pinned_get_record(&self, key: &str) -> Result<Option<Vec<u8>>, String>;
    fn pinned_list_records(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>, String>;
    fn commit_one_batch(
        &mut self,
        replace_all_rows: bool,
        row_writes: Vec<(String, String, Option<Vec<u8>>)>,
        driver_records: Vec<(String, Option<Vec<u8>>)>,
    ) -> Result<(), String>;
    fn stage_version_rows(&mut self, rows: Vec<(String, String, Vec<u8>)>) -> Result<(), String>;
    fn abort_staged_version(&mut self) -> Result<(), String>;
    fn flip_staged_version(
        &mut self,
        driver_records: Vec<(String, Option<Vec<u8>>)>,
    ) -> Result<(), String>;
}

/// Thin zero-overhead adapter exposing [`ExactPortAbiV1`] as a [`snapback6_core::port::Port`].
pub struct ExactPortAdapter<E: ExactPortAbiV1> {
    inner: E,
}

impl<E: ExactPortAbiV1> ExactPortAdapter<E> {
    pub fn new(inner: E) -> Result<Self, PortError> {
        if inner.abi_version() != EXACT_PORT_ABI_VERSION {
            return Err(PortError::Corrupt(format!(
                "unsupported ExactPortAbi version {}",
                inner.abi_version()
            )));
        }
        Ok(Self { inner })
    }

    pub fn inner(&self) -> &E {
        &self.inner
    }

    pub fn into_inner(self) -> E {
        self.inner
    }
}

pub struct ExactSnap<'a, E: ExactPortAbiV1>(&'a E);

impl<E: ExactPortAbiV1> Snapshot for ExactSnap<'_, E> {
    fn get_row(&self, collection: &str, key: &str) -> Result<Option<Vec<u8>>, PortError> {
        self.0.pinned_get_row(collection, key).map_err(PortError::Io)
    }

    fn scan_collection(&self, collection: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError> {
        self.0
            .pinned_scan_collection(collection)
            .map_err(PortError::Io)
    }

    fn get_driver_record(&self, key: &str) -> Result<Option<Vec<u8>>, PortError> {
        self.0.pinned_get_record(key).map_err(PortError::Io)
    }

    fn list_driver_records(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError> {
        self.0.pinned_list_records(prefix).map_err(PortError::Io)
    }
}

impl<E: ExactPortAbiV1> Port for ExactPortAdapter<E> {
    type Snap<'a>
        = ExactSnap<'a, E>
    where
        Self: 'a;

    fn snapshot(&self) -> Result<Self::Snap<'_>, PortError> {
        Ok(ExactSnap(&self.inner))
    }

    fn commit(&mut self, batch: Batch) -> Result<(), PortError> {
        self.inner
            .commit_one_batch(
                batch.replace_all_rows,
                batch.row_writes,
                batch.driver_records,
            )
            .map_err(PortError::Io)
    }

    fn stage_rows(&mut self, rows: Vec<(String, String, Vec<u8>)>) -> Result<(), PortError> {
        self.inner.stage_version_rows(rows).map_err(PortError::Io)
    }

    fn abort_staged(&mut self) -> Result<(), PortError> {
        self.inner.abort_staged_version().map_err(PortError::Io)
    }

    fn publish_staged(
        &mut self,
        driver_records: Vec<(String, Option<Vec<u8>>)>,
    ) -> Result<(), PortError> {
        self.inner
            .flip_staged_version(driver_records)
            .map_err(PortError::Io)
    }
}

/// Exact3 tier-3 driver wrapper over Exact's own collection port (never owns a DB).
pub struct ExactSyncDriver<E: ExactPortAbiV1> {
    driver: SyncDriver<ExactPortAdapter<E>>,
}

impl<E: ExactPortAbiV1> ExactSyncDriver<E> {
    pub fn open(
        exact_port: E,
        schema: Schema,
        limits: Limits,
        version: ClientVersion,
        incarnation: u64,
        installation: Installation,
        account_id: String,
    ) -> Result<Self, DriverError> {
        let adapter = ExactPortAdapter::new(exact_port)?;
        let driver = SyncDriver::open_or_init(
            adapter,
            schema,
            limits,
            version,
            incarnation,
            installation,
            account_id,
        )?;
        Ok(Self { driver })
    }

    pub fn driver(&self) -> &SyncDriver<ExactPortAdapter<E>> {
        &self.driver
    }

    pub fn driver_mut(&mut self) -> &mut SyncDriver<ExactPortAdapter<E>> {
        &mut self.driver
    }

    pub fn prepare_request(&self) -> Result<SyncRequest, DriverError> {
        self.driver.prepare_request()
    }

    pub fn install_reply(&mut self, reply: SyncReply) -> Result<InstallOutcome, DriverError> {
        self.driver.install_reply(reply)
    }
}

/// Non-collection `DataSource` state for a pure-Rust Exact game running beside
/// `exactSurface("world")` (LLP 5000.002 D4).
///
/// Holds ONLY non-collection reads (Tier-1 public reads, auth session status,
/// terminal sync notices) and advances strictly on explicit host poll/reload calls
/// — never invoking re-entrant host callbacks outside a runner answer.
// @ref LLP 5000.002#d4-pure-rust-exact-game-boundary-and-decoupled-auth — DataSource limited strictly to non-collection surfaces
#[derive(Clone, Debug, Default)]
pub struct SnapbackDataSource {
    reload_epoch: u64,
    signed_in_account: Option<String>,
    terminal: Option<TerminalState>,
    cached_public_queries: BTreeMap<String, serde_json::Value>,
}

impl SnapbackDataSource {
    pub fn new() -> Self {
        Self::default()
    }

    /// Called by the Exact host on UI/world hot-reload: advances epoch cleanly
    /// while preserving cached public queries and auth/terminal status without
    /// touching any re-entrant runner callback.
    pub fn on_host_reload(&mut self) {
        self.reload_epoch += 1;
    }

    pub fn reload_epoch(&self) -> u64 {
        self.reload_epoch
    }

    pub fn set_signed_in_account(&mut self, account: Option<String>) {
        self.signed_in_account = account;
    }

    pub fn set_terminal(&mut self, terminal: Option<TerminalState>) {
        self.terminal = terminal;
    }

    pub fn put_public_query_answer(&mut self, cache_key: String, answer: serde_json::Value) {
        self.cached_public_queries.insert(cache_key, answer);
    }

    /// Answer a non-collection query (`auth.status`, `sync.terminal`, or `public:<key>`).
    /// Explicitly refuses synced collection queries so synced rows never bypass Exact's port!
    pub fn query_non_collection(&self, name: &str) -> Result<serde_json::Value, String> {
        match name {
            "auth.status" => Ok(serde_json::json!({
                "signedIn": self.signed_in_account.is_some(),
                "accountId": self.signed_in_account,
                "reloadEpoch": self.reload_epoch,
            })),
            "sync.terminal" => Ok(serde_json::to_value(&self.terminal).unwrap()),
            key if key.starts_with("public:") => self
                .cached_public_queries
                .get(key)
                .cloned()
                .ok_or_else(|| format!("public query `{key}` not yet loaded")),
            other => Err(format!(
                "SnapbackDataSource serves non-collection reads only; `{other}` must read through Exact's collection port (LLP 5000.002 D4)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapback6_schema::{Audience, CollectionSpec, Convergence, GroupSpec, WriteAuthority};
    use snapback6_wire::row::{Operation, Row};

    /// Minimal fake Exact3 collection host proving `snapback6-exact` commits only
    /// through Exact's one-batch port with zero SQLite dependency.
    #[derive(Default)]
    struct FakeExactHost {
        rows: BTreeMap<(String, String), Vec<u8>>,
        records: BTreeMap<String, Vec<u8>>,
        staged: Option<BTreeMap<(String, String), Vec<u8>>>,
        batches_committed: usize,
    }

    impl ExactPortAbiV1 for FakeExactHost {
        fn pinned_get_row(&self, collection: &str, key: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(self.rows.get(&(collection.into(), key.into())).cloned())
        }
        fn pinned_scan_collection(
            &self,
            collection: &str,
        ) -> Result<BTreeMap<String, Vec<u8>>, String> {
            Ok(self
                .rows
                .iter()
                .filter(|((c, _), _)| c == collection)
                .map(|((_, k), v)| (k.clone(), v.clone()))
                .collect())
        }
        fn pinned_get_record(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(self.records.get(key).cloned())
        }
        fn pinned_list_records(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>, String> {
            Ok(self
                .records
                .iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect())
        }
        fn commit_one_batch(
            &mut self,
            replace_all_rows: bool,
            row_writes: Vec<(String, String, Option<Vec<u8>>)>,
            driver_records: Vec<(String, Option<Vec<u8>>)>,
        ) -> Result<(), String> {
            self.batches_committed += 1;
            if replace_all_rows {
                self.rows.clear();
            }
            for (c, k, v) in row_writes {
                match v {
                    Some(b) => {
                        self.rows.insert((c, k), b);
                    }
                    None => {
                        self.rows.remove(&(c, k));
                    }
                }
            }
            for (k, v) in driver_records {
                match v {
                    Some(b) => {
                        self.records.insert(k, b);
                    }
                    None => {
                        self.records.remove(&k);
                    }
                }
            }
            Ok(())
        }
        fn stage_version_rows(
            &mut self,
            rows: Vec<(String, String, Vec<u8>)>,
        ) -> Result<(), String> {
            let s = self.staged.get_or_insert_with(BTreeMap::new);
            for (c, k, v) in rows {
                s.insert((c, k), v);
            }
            Ok(())
        }
        fn abort_staged_version(&mut self) -> Result<(), String> {
            self.staged = None;
            Ok(())
        }
        fn flip_staged_version(
            &mut self,
            driver_records: Vec<(String, Option<Vec<u8>>)>,
        ) -> Result<(), String> {
            self.rows = self.staged.take().unwrap_or_default();
            for (k, v) in driver_records {
                match v {
                    Some(b) => {
                        self.records.insert(k, b);
                    }
                    None => {
                        self.records.remove(&k);
                    }
                }
            }
            Ok(())
        }
    }

    #[test]
    fn exact_driver_uses_only_exact_port_and_datasource_survives_reload() {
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

        let host = FakeExactHost::default();
        let mut exact = ExactSyncDriver::open(
            host,
            schema,
            Limits::default(),
            ClientVersion::default(),
            1,
            [5u8; 16],
            "acct:player".into(),
        )
        .unwrap();

        exact
            .driver_mut()
            .act(
                &Operation::PutIfAbsent {
                    collection: "solved_puzzles".into(),
                    key: "fox:64".into(),
                    row: Row::new(),
                },
                [9; 8],
            )
            .unwrap();
        assert_eq!(exact.driver().port().inner().batches_committed, 2); // init + act
        assert!(exact
            .driver()
            .view_collection("solved_puzzles")
            .unwrap()
            .contains_key("fox:64"));

        // Non-collection DataSource survives reload and refuses collection reads.
        let mut ds = SnapbackDataSource::new();
        ds.set_signed_in_account(Some("acct:player".into()));
        ds.put_public_query_answer(
            "public:today:2026-12-05".into(),
            serde_json::json!({ "day": "2026-12-05", "seed": 77 }),
        );
        ds.on_host_reload();
        assert_eq!(ds.query_non_collection("auth.status").unwrap()["reloadEpoch"], 1);
        assert_eq!(
            ds.query_non_collection("public:today:2026-12-05").unwrap()["seed"],
            77
        );
        assert!(ds.query_non_collection("collection:solved_puzzles").is_err());
    }
}
