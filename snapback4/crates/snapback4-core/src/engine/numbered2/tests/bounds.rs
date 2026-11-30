use std::{collections::BTreeSet, time::Instant};

use notes_reference_compare::{
    check::{Reference, apply},
    describe_call, fields,
    history::{Call, Gen},
    wire::Limits,
};
use rusqlite::Connection;

use super::super::{ledger::Ledger, packets::Installation};
use super::{Server, Wire};

#[derive(Debug, Default)]
struct Peaks {
    installations: usize,
    verdicts_per_installation: u64,
    verdicts_total: usize,
    live: usize,
    gone: usize,
    starts: usize,
    restarts: usize,
    stopped_commit: usize,
    stopped_rollback: usize,
    floor_nonzero: usize,
}

struct Audit {
    limits: Limits,
    tables: Vec<String>,
    count_sql: String,
    initial_counts: Vec<usize>,
    installed: BTreeSet<Installation>,
    peaks: Peaks,
}

impl Audit {
    fn new(conn: &Connection, limits: Limits) -> Self {
        let tables = tables(conn);
        let count_sql = format!(
            "SELECT {}",
            tables
                .iter()
                .map(|name| format!("(SELECT COUNT(*) FROM \"{}\")", name.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let initial_counts = counts(conn, &count_sql, tables.len());
        Self {
            limits,
            tables,
            count_sql,
            initial_counts,
            installed: BTreeSet::new(),
            peaks: Peaks::default(),
        }
    }

    fn observe(&mut self, conn: &Connection, call: &Call, index: usize) {
        match call {
            Call::Register(id) => {
                self.installed.insert(*id);
            }
            Call::Start { .. } => {
                self.installed.clear();
                self.peaks.starts += 1;
            }
            Call::Restart => self.peaks.restarts += 1,
            Call::StopRequest(_, choice) | Call::StopOther(_, choice) => {
                if choice & 1 == 0 {
                    self.peaks.stopped_commit += 1;
                } else {
                    self.peaks.stopped_rollback += 1;
                }
            }
            _ => {}
        }

        assert_eq!(
            tables(conn),
            self.tables,
            "call {index}: new or missing table"
        );
        let mut verdicts = 0;
        let mut notes = 0;
        for (column, count) in counts(conn, &self.count_sql, self.tables.len())
            .into_iter()
            .enumerate()
        {
            let expected = match self.tables[column].as_str() {
                "_road2_head" => 1,
                "_road2_peers" => self.installed.len(),
                "_road2_verdicts" => {
                    verdicts = count;
                    assert!(
                        count <= self.installed.len() * usize::from(self.limits.kept),
                        "call {index}: verdict table exceeds KEPT per registered installation in aggregate"
                    );
                    continue;
                }
                "_road2_notes" => {
                    notes = count;
                    continue;
                }
                _ => self.initial_counts[column],
            };
            assert_eq!(count, expected, "call {index}: {}", self.tables[column]);
        }
        self.audit_notes(conn, notes, index);
        self.audit_peers(conn, verdicts, index);
    }

    fn audit_notes(&mut self, conn: &Connection, count: usize, index: usize) {
        let head = Ledger(conn).head().unwrap();
        assert_eq!(head.limits, self.limits.into(), "call {index}: limits");
        assert!(
            head.floor <= head.position,
            "call {index}: floor above head"
        );
        let (live, oldest_removed, latest): (i64, Option<[u8; 8]>, Option<[u8; 8]>) = conn
            .prepare_cached(
                "SELECT COUNT(title), MIN(CASE WHEN title IS NULL THEN position END), MAX(position)
                 FROM _road2_notes",
            )
            .unwrap()
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap();
        let live = usize::try_from(live).unwrap();
        let gone = count - live;
        assert!(
            live <= usize::from(self.limits.rows),
            "call {index}: live count {live} exceeds ROWS"
        );
        assert!(
            gone <= usize::from(self.limits.gone),
            "call {index}: removal count {gone} exceeds GONE"
        );
        if let Some(oldest) = oldest_removed {
            assert!(
                u64::from_be_bytes(oldest) > head.floor,
                "call {index}: a removal lives below or at floor"
            );
        }
        if let Some(latest) = latest {
            assert!(
                u64::from_be_bytes(latest) <= head.position,
                "call {index}: note stamped after head"
            );
        }
        self.peaks.live = self.peaks.live.max(live);
        self.peaks.gone = self.peaks.gone.max(gone);
        self.peaks.floor_nonzero += usize::from(head.floor != 0);
    }

    fn audit_peers(&mut self, conn: &Connection, count: usize, index: usize) {
        let mut query = conn
            .prepare_cached(
                "SELECT p.id, p.frontier, p.acknowledged, length(p.anchor),
                    COUNT(v.number), MIN(v.number), MAX(v.number)
             FROM _road2_peers p LEFT JOIN _road2_verdicts v ON v.id = p.id
             GROUP BY p.id ORDER BY p.id",
            )
            .unwrap();
        let mut peers = query.query([]).unwrap();
        let mut seen = 0;
        for id in &self.installed {
            let row = peers.next().unwrap().unwrap();
            assert_eq!(
                row.get::<_, Installation>(0).unwrap(),
                *id,
                "call {index}: wrong peer"
            );
            let frontier = u64::from_be_bytes(row.get(1).unwrap());
            let ack = u64::from_be_bytes(row.get(2).unwrap());
            assert_eq!(
                row.get::<_, i64>(3).unwrap(),
                32,
                "call {index}: missing ACK chain"
            );
            let kept = u64::try_from(row.get::<_, i64>(4).unwrap()).unwrap();
            assert_eq!(
                Some(kept),
                frontier.checked_sub(ack),
                "call {index}: wrong retained interval"
            );
            assert!(
                kept <= u64::from(self.limits.kept),
                "call {index}: a peer exceeds KEPT"
            );
            if kept > 0 {
                let least = u64::from_be_bytes(row.get(5).unwrap());
                let greatest = u64::from_be_bytes(row.get(6).unwrap());
                assert_eq!(
                    (least, greatest),
                    (ack + 1, frontier),
                    "call {index}: verdict outside the retained interval"
                );
            }
            seen += usize::try_from(kept).unwrap();
            self.peaks.verdicts_per_installation = self.peaks.verdicts_per_installation.max(kept);
        }
        assert!(
            peers.next().unwrap().is_none(),
            "call {index}: unexpected peer"
        );
        assert_eq!(seen, count, "call {index}: orphan verdict");
        self.peaks.installations = self.peaks.installations.max(self.installed.len());
        self.peaks.verdicts_total = self.peaks.verdicts_total.max(count);
    }
}

fn tables(conn: &Connection) -> Vec<String> {
    conn.prepare_cached("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn counts(conn: &Connection, sql: &str, len: usize) -> Vec<usize> {
    conn.prepare_cached(sql)
        .unwrap()
        .query_row([], |row| {
            (0..len)
                .map(|i| Ok(usize::try_from(row.get::<_, i64>(i)?).unwrap()))
                .collect()
        })
        .unwrap()
}

#[test]
#[ignore = "100,000 generated calls and an audit of every table after each, at each limits value"]
fn state_bounds() {
    const CALLS: usize = 100_000;
    for limits in Limits::PAGE {
        let start = Instant::now();
        let mut generator = Gen::new(1, limits);
        let mut server = Server::<false>::start(generator.incarnation, limits, generator.start);
        let mut reference = Reference::start(generator.incarnation, limits, generator.start);
        let mut audit = Audit::new(server.0.store.as_ref().unwrap().conn(), limits);
        for index in 1..=CALLS {
            generator.held = reference.held();
            let call = generator.next();
            let expected = reference.step(&call);
            let reply = apply(&mut server, &call, limits);
            assert!(
                reference.take(&expected, &reply),
                "call {index}: {}\nactual: {:?}\nreference: {:?}",
                describe_call(&call, limits),
                fields(&call, &reply, limits),
                expected
                    .iter()
                    .map(|bytes| fields(&call, bytes, limits))
                    .collect::<Vec<_>>(),
            );
            audit.observe(server.0.store.as_ref().unwrap().conn(), &call, index);
            generator.learn(&call, &reply);
        }
        println!(
            "{limits:?}, {CALLS} calls, {} tables after every call in {:.3}s: {:?}",
            audit.tables.len(),
            start.elapsed().as_secs_f64(),
            audit.peaks,
        );
    }
}
