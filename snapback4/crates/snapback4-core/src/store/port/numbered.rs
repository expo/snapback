//! SQLite custody for the test-only numbered protocol. The engine supplies
//! decisions. These operations use its existing writer or reader transaction.

use super::{AnyTx, ReadSnapshot, handles::SqliteTx};
use crate::RuntimeError;
use rusqlite::{Connection, OptionalExtension, Row, params};

type Hash = [u8; 32];
type Id = [u8; 16];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frontier {
    pub number: u64,
    pub chain: Hash,
    pub ack: u64,
}

pub(crate) struct Proof {
    pub write_id: Id,
    pub digest: Hash,
    pub chain: Hash,
}

pub(crate) struct Decision<'a> {
    pub number: u64,
    pub proof: Proof,
    pub cut: u64,
    pub verdict: u8,
    pub repeated_key: Option<&'a str>,
}

pub(crate) struct Evidence {
    pub number: u64,
    pub verdict: u8,
    pub repeated_key: Option<String>,
}

pub(crate) struct Numbered<'a>(&'a Connection);

impl AnyTx<'_> {
    pub(crate) fn numbered(&self) -> Result<Numbered<'_>, RuntimeError> {
        match self {
            Self::Sqlite(SqliteTx(tx)) => Ok(Numbered(tx.conn())),
            #[cfg(feature = "postgres")]
            Self::Postgres(_) => Err(RuntimeError::StoreUnsupported {
                family: "numbered Notes fixture",
            }),
        }
    }
}

impl ReadSnapshot<'_> {
    pub(crate) fn numbered(&self) -> Result<Numbered<'_>, RuntimeError> {
        self.tx.numbered()
    }
}

impl Numbered<'_> {
    pub(crate) fn initialize(&self) -> Result<(), RuntimeError> {
        self.0.execute_batch(
            "CREATE TABLE _road1_clock (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                 cut INTEGER NOT NULL
             );
             INSERT INTO _road1_clock VALUES (1, 0);
             CREATE TABLE _road1_installations (
                 id BLOB PRIMARY KEY, incarnation BLOB NOT NULL, frontier INTEGER NOT NULL,
                 chain BLOB NOT NULL, ack INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE _road1_decisions (
                 installation BLOB NOT NULL, number INTEGER NOT NULL,
                 write_id BLOB NOT NULL, digest BLOB NOT NULL, chain BLOB NOT NULL,
                 cut INTEGER NOT NULL, verdict INTEGER NOT NULL, repeated_key TEXT,
                 PRIMARY KEY (installation, number)
             ) WITHOUT ROWID;
             CREATE TABLE _road1_write_ids (
                 id BLOB PRIMARY KEY, digest BLOB NOT NULL, verdict INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE _road1_changes (
                 id TEXT PRIMARY KEY, cut INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE INDEX _road1_changes_by_cut ON _road1_changes (cut);",
        )?;
        Ok(())
    }

    pub(crate) fn register(
        &self,
        peer: &Id,
        incarnation: u64,
        genesis: &Hash,
    ) -> Result<(), RuntimeError> {
        let inserted = self.0.execute(
            "INSERT OR IGNORE INTO _road1_installations VALUES (?1, ?2, 0, ?3, 0)",
            params![peer, incarnation.to_be_bytes(), genesis],
        )?;
        if inserted == 0 && self.frontier(peer, incarnation)?.is_none() {
            return Err(RuntimeError::Store(
                "installation belongs to an earlier incarnation".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn cut(&self) -> Result<u64, RuntimeError> {
        Ok(self.0.query_row(
            "SELECT cut FROM _road1_clock WHERE singleton = 1",
            [],
            |row| read_number(row, 0),
        )?)
    }

    pub(crate) fn set_cut(&self, cut: u64) -> Result<(), RuntimeError> {
        self.0.execute(
            "UPDATE _road1_clock SET cut = ?1 WHERE singleton = 1",
            [stored_number(cut)?],
        )?;
        Ok(())
    }

    pub(crate) fn frontier(
        &self,
        peer: &Id,
        incarnation: u64,
    ) -> Result<Option<Frontier>, RuntimeError> {
        Ok(self
            .0
            .query_row(
                "SELECT frontier, chain, ack FROM _road1_installations WHERE id = ?1 AND incarnation = ?2",
                params![peer, incarnation.to_be_bytes()],
                |row| {
                    Ok(Frontier {
                        number: read_number(row, 0)?,
                        chain: row.get(1)?,
                        ack: read_number(row, 2)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn set_frontier(&self, peer: &Id, frontier: Frontier) -> Result<(), RuntimeError> {
        self.0.execute(
            "UPDATE _road1_installations SET frontier = ?2, chain = ?3, ack = ?4 WHERE id = ?1",
            params![
                peer,
                stored_number(frontier.number)?,
                frontier.chain,
                stored_number(frontier.ack)?
            ],
        )?;
        Ok(())
    }

    pub(crate) fn proof(&self, peer: &Id, number: u64) -> Result<Proof, RuntimeError> {
        Ok(self.0.query_row(
            "SELECT write_id, digest, chain FROM _road1_decisions
             WHERE installation = ?1 AND number = ?2",
            params![peer, stored_number(number)?],
            |row| {
                Ok(Proof {
                    write_id: row.get(0)?,
                    digest: row.get(1)?,
                    chain: row.get(2)?,
                })
            },
        )?)
    }

    pub(crate) fn record(&self, peer: &Id, decision: Decision<'_>) -> Result<(), RuntimeError> {
        self.0.execute(
            "INSERT INTO _road1_decisions VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                peer,
                stored_number(decision.number)?,
                decision.proof.write_id,
                decision.proof.digest,
                decision.proof.chain,
                stored_number(decision.cut)?,
                decision.verdict,
                decision.repeated_key,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn write_id(&self, id: &Id) -> Result<Option<(Hash, u8)>, RuntimeError> {
        Ok(self
            .0
            .query_row(
                "SELECT digest, verdict FROM _road1_write_ids WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn record_write_id(
        &self,
        id: &Id,
        digest: &Hash,
        verdict: u8,
    ) -> Result<(), RuntimeError> {
        self.0.execute(
            "INSERT INTO _road1_write_ids VALUES (?1, ?2, ?3)",
            params![id, digest, verdict],
        )?;
        Ok(())
    }

    pub(crate) fn mark_change(&self, id: &str, cut: u64) -> Result<(), RuntimeError> {
        self.0.execute(
            "INSERT INTO _road1_changes VALUES (?1, ?2)
             ON CONFLICT (id) DO UPDATE SET cut = excluded.cut",
            params![id, stored_number(cut)?],
        )?;
        Ok(())
    }

    pub(crate) fn changed(&self, base: u64, limit: usize) -> Result<Vec<String>, RuntimeError> {
        let mut sql = self
            .0
            .prepare_cached("SELECT id FROM _road1_changes WHERE cut > ?1 ORDER BY cut LIMIT ?2")?;
        Ok(sql
            .query_map(params![stored_number(base)?, limit as i64], |row| {
                row.get(0)
            })?
            .collect::<Result<_, _>>()?)
    }

    pub(crate) fn evidence(
        &self,
        peer: &Id,
        ack: u64,
        replay: (u64, u64),
        limit: usize,
    ) -> Result<Vec<Evidence>, RuntimeError> {
        let mut sql = self.0.prepare_cached(
            "SELECT number, verdict, repeated_key FROM _road1_decisions
             WHERE installation = ?1 AND number BETWEEN ?2 AND ?3
             UNION ALL
             SELECT number, verdict, repeated_key FROM _road1_decisions
             WHERE installation = ?1 AND number > ?4
             ORDER BY number LIMIT ?5",
        )?;
        Ok(sql
            .query_map(
                params![
                    peer,
                    stored_number(replay.0)?,
                    stored_number(replay.1)?,
                    stored_number(ack)?,
                    limit as i64
                ],
                |row| {
                    Ok(Evidence {
                        number: read_number(row, 0)?,
                        verdict: row.get(1)?,
                        repeated_key: row.get(2)?,
                    })
                },
            )?
            .collect::<Result<_, _>>()?)
    }
}

fn stored_number(number: u64) -> Result<i64, RuntimeError> {
    i64::try_from(number)
        .map_err(|_| RuntimeError::Store("numbered SQLite counter overflow".into()))
}

fn read_number(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value = row.get::<_, i64>(column)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}
