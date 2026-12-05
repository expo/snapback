//! Standalone Rust SQLite `Port` adapter (`SqlitePort`) for non-Exact Rust apps
//! (Bevy, winit, gpui, TUI, CLIs, desktop/mobile Rust cores).
//!
//! Uses WAL mode + `synchronous = FULL`, one atomic SQLite transaction per `Batch`,
//! and an unpublished staging table published by one atomic flip. Never linked into
//! `snapback6-exact` (LLP 5000.002 D1).

// @ref LLP 5000.002#d1-peer-adapter-crate-stack-and-separate-online-client — standalone SQLite peer Port adapter
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use snapback6_core::port::{Batch, Port, PortError, Snapshot};

pub struct SqlitePort {
    conn: Connection,
}

impl SqlitePort {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, PortError> {
        let conn = Connection::open(path).map_err(|e| PortError::Io(e.to_string()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, PortError> {
        let conn = Connection::open_in_memory().map_err(|e| PortError::Io(e.to_string()))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, PortError> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS sb6_rows (
                 collection TEXT NOT NULL,
                 row_key TEXT NOT NULL,
                 value BLOB NOT NULL,
                 PRIMARY KEY (collection, row_key)
             );
             CREATE TABLE IF NOT EXISTS sb6_staged_rows (
                 collection TEXT NOT NULL,
                 row_key TEXT NOT NULL,
                 value BLOB NOT NULL,
                 PRIMARY KEY (collection, row_key)
             );
             CREATE TABLE IF NOT EXISTS sb6_records (
                 record_key TEXT PRIMARY KEY,
                 value BLOB NOT NULL
             );",
        )
        .map_err(|e| PortError::Io(e.to_string()))?;
        Ok(Self { conn })
    }
}

pub struct SqliteSnap<'a> {
    conn: &'a Connection,
}

impl Snapshot for SqliteSnap<'_> {
    fn get_row(&self, collection: &str, key: &str) -> Result<Option<Vec<u8>>, PortError> {
        self.conn
            .query_row(
                "SELECT value FROM sb6_rows WHERE collection = ?1 AND row_key = ?2",
                params![collection, key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| PortError::Io(e.to_string()))
    }

    fn scan_collection(&self, collection: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError> {
        let mut stmt = self
            .conn
            .prepare("SELECT row_key, value FROM sb6_rows WHERE collection = ?1 ORDER BY row_key")
            .map_err(|e| PortError::Io(e.to_string()))?;
        let mut rows = stmt
            .query(params![collection])
            .map_err(|e| PortError::Io(e.to_string()))?;
        let mut out = BTreeMap::new();
        while let Some(row) = rows.next().map_err(|e| PortError::Io(e.to_string()))? {
            let k: String = row.get(0).map_err(|e| PortError::Io(e.to_string()))?;
            let v: Vec<u8> = row.get(1).map_err(|e| PortError::Io(e.to_string()))?;
            out.insert(k, v);
        }
        Ok(out)
    }

    fn get_driver_record(&self, key: &str) -> Result<Option<Vec<u8>>, PortError> {
        self.conn
            .query_row(
                "SELECT value FROM sb6_records WHERE record_key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| PortError::Io(e.to_string()))
    }

    fn list_driver_records(&self, prefix: &str) -> Result<BTreeMap<String, Vec<u8>>, PortError> {
        let mut stmt = self
            .conn
            .prepare("SELECT record_key, value FROM sb6_records ORDER BY record_key")
            .map_err(|e| PortError::Io(e.to_string()))?;
        let mut rows = stmt.query([]).map_err(|e| PortError::Io(e.to_string()))?;
        let mut out = BTreeMap::new();
        while let Some(row) = rows.next().map_err(|e| PortError::Io(e.to_string()))? {
            let k: String = row.get(0).map_err(|e| PortError::Io(e.to_string()))?;
            if k.starts_with(prefix) {
                let v: Vec<u8> = row.get(1).map_err(|e| PortError::Io(e.to_string()))?;
                out.insert(k, v);
            }
        }
        Ok(out)
    }
}

impl Port for SqlitePort {
    type Snap<'a> = SqliteSnap<'a>;

    fn snapshot(&self) -> Result<Self::Snap<'_>, PortError> {
        Ok(SqliteSnap { conn: &self.conn })
    }

    fn commit(&mut self, batch: Batch) -> Result<(), PortError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| PortError::Io(e.to_string()))?;
        if batch.replace_all_rows {
            tx.execute("DELETE FROM sb6_rows", [])
                .map_err(|e| PortError::Io(e.to_string()))?;
        }
        for (c, k, v) in batch.row_writes {
            match v {
                Some(bytes) => {
                    tx.execute(
                        "INSERT INTO sb6_rows (collection, row_key, value) VALUES (?1, ?2, ?3)
                         ON CONFLICT(collection, row_key) DO UPDATE SET value = excluded.value",
                        params![c, k, bytes],
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?;
                }
                None => {
                    tx.execute(
                        "DELETE FROM sb6_rows WHERE collection = ?1 AND row_key = ?2",
                        params![c, k],
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?;
                }
            }
        }
        for (k, v) in batch.driver_records {
            match v {
                Some(bytes) => {
                    tx.execute(
                        "INSERT INTO sb6_records (record_key, value) VALUES (?1, ?2)
                         ON CONFLICT(record_key) DO UPDATE SET value = excluded.value",
                        params![k, bytes],
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?;
                }
                None => {
                    tx.execute("DELETE FROM sb6_records WHERE record_key = ?1", params![k])
                        .map_err(|e| PortError::Io(e.to_string()))?;
                }
            }
        }
        tx.commit().map_err(|e| PortError::Io(e.to_string()))?;
        Ok(())
    }

    fn stage_rows(&mut self, rows: Vec<(String, String, Vec<u8>)>) -> Result<(), PortError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| PortError::Io(e.to_string()))?;
        for (c, k, v) in rows {
            tx.execute(
                "INSERT INTO sb6_staged_rows (collection, row_key, value) VALUES (?1, ?2, ?3)
                 ON CONFLICT(collection, row_key) DO UPDATE SET value = excluded.value",
                params![c, k, v],
            )
            .map_err(|e| PortError::Io(e.to_string()))?;
        }
        tx.commit().map_err(|e| PortError::Io(e.to_string()))?;
        Ok(())
    }

    fn abort_staged(&mut self) -> Result<(), PortError> {
        self.conn
            .execute("DELETE FROM sb6_staged_rows", [])
            .map_err(|e| PortError::Io(e.to_string()))?;
        Ok(())
    }

    fn publish_staged(
        &mut self,
        driver_records: Vec<(String, Option<Vec<u8>>)>,
    ) -> Result<(), PortError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| PortError::Io(e.to_string()))?;
        tx.execute("DELETE FROM sb6_rows", [])
            .map_err(|e| PortError::Io(e.to_string()))?;
        tx.execute(
            "INSERT INTO sb6_rows (collection, row_key, value)
             SELECT collection, row_key, value FROM sb6_staged_rows",
            [],
        )
        .map_err(|e| PortError::Io(e.to_string()))?;
        tx.execute("DELETE FROM sb6_staged_rows", [])
            .map_err(|e| PortError::Io(e.to_string()))?;
        for (k, v) in driver_records {
            match v {
                Some(bytes) => {
                    tx.execute(
                        "INSERT INTO sb6_records (record_key, value) VALUES (?1, ?2)
                         ON CONFLICT(record_key) DO UPDATE SET value = excluded.value",
                        params![k, bytes],
                    )
                    .map_err(|e| PortError::Io(e.to_string()))?;
                }
                None => {
                    tx.execute("DELETE FROM sb6_records WHERE record_key = ?1", params![k])
                        .map_err(|e| PortError::Io(e.to_string()))?;
                }
            }
        }
        tx.commit().map_err(|e| PortError::Io(e.to_string()))?;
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

    #[test]
    fn sqlite_port_persists_across_reopen_and_stages_invisibly() {
        let dir = std::env::temp_dir().join(format!("sb6-standalone-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("client.sqlite");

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

        {
            let mut port = SqlitePort::open(&db).unwrap();
            port.stage_rows(vec![("solved_puzzles".into(), "staged:1".into(), Row::new().encode())])
                .unwrap();
            // Staged rows are invisible before publication!
            assert!(port
                .snapshot()
                .unwrap()
                .get_row("solved_puzzles", "staged:1")
                .unwrap()
                .is_none());
            port.publish_staged(vec![]).unwrap();
            assert!(port
                .snapshot()
                .unwrap()
                .get_row("solved_puzzles", "staged:1")
                .unwrap()
                .is_some());

            let mut driver = SyncDriver::open_or_init(
                port,
                schema.clone(),
                Limits::default(),
                ClientVersion::default(),
                1,
                [8u8; 16],
                "acct:rust".into(),
            )
            .unwrap();
            driver
                .act(
                    &Operation::PutIfAbsent {
                        collection: "solved_puzzles".into(),
                        key: "owl:100".into(),
                        row: Row::new(),
                    },
                    [7; 8],
                )
                .unwrap();
        }

        // Reopen from disk: both confirmed staged row and pending action survived.
        let reopened = SyncDriver::open_or_init(
            SqlitePort::open(&db).unwrap(),
            schema,
            Limits::default(),
            ClientVersion::default(),
            1,
            [8u8; 16],
            "acct:rust".into(),
        )
        .unwrap();
        let view = reopened.view_collection("solved_puzzles").unwrap();
        assert!(view.contains_key("staged:1"));
        assert!(view.contains_key("owl:100"));
        assert_eq!(reopened.pending_actions().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
