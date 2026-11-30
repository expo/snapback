//! The Notes profile's tables within the engine's SQLite store (WIRE.md §5.4).

use notes_reference_compare::wire::Limits;
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::packets::{BODY_MAX, Chain, Edit, Image, Installation, Outcome, Reason, TITLE_MAX};
use crate::RuntimeError;

type Result<T> = std::result::Result<T, RuntimeError>;

pub(super) struct Head {
    pub incarnation: u64,
    pub limits: Limits,
    pub position: u64,
    pub floor: u64,
}

pub(super) struct Peer {
    pub frontier: u64,
    pub acknowledged: u64,
    pub anchor: Chain,
}

pub(super) struct Ledger<'a>(pub &'a Connection);

// Big-endian BLOBs preserve unsigned ordering in indexed ranges, including
// the suite's starting positions above SQLite's signed integer maximum.
fn number(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    Ok(u64::from_be_bytes(row.get(index)?))
}

impl Ledger<'_> {
    pub(super) fn initialize(&self, incarnation: u64, l: Limits, position: u64) -> Result<()> {
        assert!(l.run > 0 && l.kept > 0 && l.rows > 0 && l.gone > 0);
        self.0.execute_batch(
            "CREATE TABLE _road2_head (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                 incarnation BLOB NOT NULL, position BLOB NOT NULL, floor BLOB NOT NULL,
                 run INTEGER NOT NULL, kept INTEGER NOT NULL, rows INTEGER NOT NULL, gone INTEGER NOT NULL
             );
             CREATE TABLE _road2_peers (
                 id BLOB PRIMARY KEY, frontier BLOB NOT NULL,
                 acknowledged BLOB NOT NULL, anchor BLOB NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE _road2_verdicts (
                 id BLOB NOT NULL, number BLOB NOT NULL, chain BLOB NOT NULL, reason INTEGER,
                 PRIMARY KEY (id, number)
             ) WITHOUT ROWID;
             CREATE TABLE _road2_notes (
                 key BLOB PRIMARY KEY, position BLOB NOT NULL, title BLOB, body BLOB,
                 CHECK ((title IS NULL) = (body IS NULL))
             ) WITHOUT ROWID;
             CREATE INDEX _road2_notes_by_position ON _road2_notes (position);
             CREATE INDEX _road2_removals_by_position ON _road2_notes (position) WHERE title IS NULL;",
        )?;
        self.0.execute(
            "INSERT INTO _road2_head VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                incarnation.to_be_bytes(),
                position.to_be_bytes(),
                0u64.to_be_bytes(),
                l.run,
                l.kept,
                l.rows,
                l.gone
            ],
        )?;
        Ok(())
    }

    pub(super) fn head(&self) -> Result<Head> {
        Ok(self.0.prepare_cached(
            "SELECT incarnation, position, floor, run, kept, rows, gone FROM _road2_head WHERE singleton = 1",
        )?.query_row([], |row| {
            Ok(Head {
                incarnation: number(row, 0)?,
                position: number(row, 1)?,
                floor: number(row, 2)?,
                limits: Limits {
                    run: row.get(3)?,
                    kept: row.get(4)?,
                    rows: row.get(5)?,
                    gone: row.get(6)?,
                },
            })
        })?)
    }

    pub(super) fn register(&self, id: Installation, anchor: Chain) -> Result<()> {
        self.0
            .prepare_cached("INSERT OR IGNORE INTO _road2_peers VALUES (?1, ?2, ?2, ?3)")?
            .execute(params![id, 0u64.to_be_bytes(), anchor])?;
        Ok(())
    }

    pub(super) fn peer(&self, id: Installation) -> Result<Option<Peer>> {
        Ok(self
            .0
            .prepare_cached(
                "SELECT frontier, acknowledged, anchor FROM _road2_peers WHERE id = ?1",
            )?
            .query_row([id], |row| {
                Ok(Peer {
                    frontier: number(row, 0)?,
                    acknowledged: number(row, 1)?,
                    anchor: row.get(2)?,
                })
            })
            .optional()?)
    }

    pub(super) fn save_peer(&self, id: Installation, peer: &Peer) -> Result<()> {
        self.0.prepare_cached(
            "UPDATE _road2_peers SET frontier = ?2, acknowledged = ?3, anchor = ?4 WHERE id = ?1",
        )?.execute(params![
            id,
            peer.frontier.to_be_bytes(),
            peer.acknowledged.to_be_bytes(),
            peer.anchor,
        ])?;
        Ok(())
    }

    pub(super) fn chain(&self, id: Installation, n: u64) -> Result<Chain> {
        Ok(self
            .0
            .prepare_cached("SELECT chain FROM _road2_verdicts WHERE id = ?1 AND number = ?2")?
            .query_row(params![id, n.to_be_bytes()], |row| row.get(0))?)
    }

    pub(super) fn chains(&self, id: Installation, first: u64, last: u64) -> Result<Vec<Chain>> {
        if first > last {
            return Ok(Vec::new());
        }
        Ok(self.0.prepare_cached(
            "SELECT chain FROM _road2_verdicts WHERE id = ?1 AND number BETWEEN ?2 AND ?3 ORDER BY number",
        )?.query_map(params![id, first.to_be_bytes(), last.to_be_bytes()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(super) fn forget(&self, id: Installation, acknowledged: u64) -> Result<()> {
        self.0
            .prepare_cached("DELETE FROM _road2_verdicts WHERE id = ?1 AND number <= ?2")?
            .execute(params![id, acknowledged.to_be_bytes()])?;
        Ok(())
    }

    pub(super) fn record(
        &self,
        id: Installation,
        n: u64,
        chain: Chain,
        reason: Option<Reason>,
    ) -> Result<()> {
        self.0
            .prepare_cached("INSERT INTO _road2_verdicts VALUES (?1, ?2, ?3, ?4)")?
            .execute(params![
                id,
                n.to_be_bytes(),
                chain,
                reason.map(|reason| reason as u8)
            ])?;
        Ok(())
    }

    pub(super) fn outcomes(&self, id: Installation) -> Result<Vec<Outcome>> {
        Ok(self
            .0
            .prepare_cached(
                "SELECT number, reason FROM _road2_verdicts WHERE id = ?1 ORDER BY number",
            )?
            .query_map([id], |row| {
                Ok(Outcome {
                    number: number(row, 0)?,
                    reason: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(super) fn save_position(&self, h: &Head) -> Result<()> {
        self.0
            .prepare_cached("UPDATE _road2_head SET position = ?1, floor = ?2 WHERE singleton = 1")?
            .execute(params![h.position.to_be_bytes(), h.floor.to_be_bytes()])?;
        Ok(())
    }

    pub(super) fn owed(&self, base: u64, limit: u32) -> Result<Vec<Image>> {
        Ok(self.0.prepare_cached(
            "SELECT key, title, body FROM _road2_notes WHERE position > ?1 ORDER BY key LIMIT ?2",
        )?.query_map(params![base.to_be_bytes(), limit], image)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(super) fn whole(&self) -> Result<Vec<Image>> {
        Ok(self
            .0
            .prepare_cached(
                "SELECT key, title, body FROM _road2_notes WHERE title IS NOT NULL ORDER BY key",
            )?
            .query_map([], image)?
            .collect::<rusqlite::Result<_>>()?)
    }

    // §5.3 projects only the column needed to decide equality or the append.
    pub(super) fn title(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self
            .0
            .prepare_cached("SELECT title FROM _road2_notes WHERE key = ?1 AND title IS NOT NULL")?
            .query_row([key], |row| row.get(0))
            .optional()?)
    }

    fn body(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self
            .0
            .prepare_cached("SELECT body FROM _road2_notes WHERE key = ?1 AND title IS NOT NULL")?
            .query_row([key], |row| row.get(0))
            .optional()?)
    }

    fn live(&self, key: &[u8]) -> Result<bool> {
        Ok(self
            .0
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM _road2_notes WHERE key = ?1 AND title IS NOT NULL)",
            )?
            .query_row([key], |row| row.get(0))?)
    }

    pub(super) fn judge<'a>(&self, bytes: &'a [u8], rows: u16) -> Result<Judgment<'a>> {
        use Judgment::{Changed, Refused, Unchanged};
        let Some(edit) = Edit::decode(bytes) else {
            return Ok(Refused(Reason::Malformed));
        };
        Ok(match edit {
            Edit::Add(_, title) | Edit::Replace(_, title) if title.len() > TITLE_MAX => {
                Refused(Reason::TitleTooLong)
            }
            Edit::Add(key, title) => {
                let state: u8 = self.0.prepare_cached(
                    "SELECT CASE
                         WHEN EXISTS(SELECT 1 FROM _road2_notes WHERE key = ?1 AND title IS NOT NULL) THEN 1
                         WHEN EXISTS(SELECT 1 FROM _road2_notes WHERE title IS NOT NULL LIMIT 1 OFFSET ?2) THEN 2
                         ELSE 0 END",
                )?.query_row(params![key, rows - 1], |row| row.get(0))?;
                match state {
                    0 => Changed(Change::Add(key, title)),
                    1 => Refused(Reason::Exists),
                    _ => Refused(Reason::Full),
                }
            }
            Edit::Replace(key, title) => match self.title(key)? {
                None => Refused(Reason::Missing),
                Some(current) if current == title => Unchanged,
                Some(_) => Changed(Change::Title(key, title)),
            },
            Edit::Remove(key) if self.live(key)? => Changed(Change::Remove(key)),
            Edit::Remove(_) => Unchanged,
            Edit::Append(key, text) if text.is_empty() => {
                if self.live(key)? {
                    Unchanged
                } else {
                    Refused(Reason::Missing)
                }
            }
            Edit::Append(key, text) => match self.body(key)? {
                None => Refused(Reason::Missing),
                Some(body) if body.len() + text.len() > BODY_MAX => Refused(Reason::BodyTooLong),
                Some(mut body) => {
                    body.extend_from_slice(text);
                    Changed(Change::Body(key, body))
                }
            },
        })
    }

    pub(super) fn change(&self, change: Change<'_>, head: &mut Head) -> Result<()> {
        let position = head.position.to_be_bytes();
        match change {
            Change::Add(key, title) => {
                self.0.prepare_cached(
                    "INSERT INTO _road2_notes VALUES (?1, ?2, ?3, X'')
                     ON CONFLICT (key) DO UPDATE SET position = excluded.position, title = excluded.title, body = excluded.body",
                )?.execute(params![key, position, title])?;
            }
            Change::Title(key, title) => {
                self.0
                    .prepare_cached(
                        "UPDATE _road2_notes SET position = ?2, title = ?3 WHERE key = ?1",
                    )?
                    .execute(params![key, position, title])?;
            }
            Change::Body(key, body) => {
                self.0
                    .prepare_cached(
                        "UPDATE _road2_notes SET position = ?2, body = ?3 WHERE key = ?1",
                    )?
                    .execute(params![key, position, body])?;
            }
            Change::Remove(key) => {
                self.0.prepare_cached(
                    "UPDATE _road2_notes SET position = ?2, title = NULL, body = NULL WHERE key = ?1",
                )?.execute(params![key, position])?;
                // Before this change there were at most GONE removals, so the
                // row after the newest GONE, if any, is the sole eviction.
                let dropped = self
                    .0
                    .prepare_cached(
                        "DELETE FROM _road2_notes WHERE key = (
                         SELECT key FROM _road2_notes WHERE title IS NULL
                         ORDER BY position DESC LIMIT 1 OFFSET ?1
                     ) RETURNING position",
                    )?
                    .query_row([head.limits.gone], |row| number(row, 0))
                    .optional()?;
                if let Some(position) = dropped {
                    head.floor = position;
                }
            }
        }
        Ok(())
    }
}

pub(super) enum Judgment<'a> {
    Refused(Reason),
    Unchanged,
    Changed(Change<'a>),
}

pub(super) enum Change<'a> {
    Add(&'a [u8], &'a [u8]),
    Title(&'a [u8], &'a [u8]),
    Body(&'a [u8], Vec<u8>),
    Remove(&'a [u8]),
}

fn image(row: &Row<'_>) -> rusqlite::Result<Image> {
    let title = row.get::<_, Option<Vec<u8>>>(1)?;
    Ok(Image {
        key: row.get(0)?,
        row: title
            .map(|title| row.get(2).map(|body| (title, body)))
            .transpose()?,
    })
}
