use std::sync::atomic::Ordering;

use notes_reference::wire::{Entry as V1Entry, Peer as V1Peer};
use rusqlite::Connection;

use super::super::{
    ledger::Ledger,
    packets::{BODY_MAX, TITLE_MAX},
    server::Directory,
    target,
};
use super::{
    ALICE, INCARNATION, Limits, Scope, Server, Wire, decoded, operation, request, request_after,
    server,
};
use crate::{
    store::Store,
    store_port::{
        AnyStore,
        numbered::{Decision, Frontier, Proof},
    },
};

fn store(server: &Server) -> &Store {
    server.0.store.as_ref().unwrap()
}

#[test]
fn removal_floor() {
    let limits = Limits::APART;
    let mut server = Server::start(INCARNATION, limits, 0);
    server.register(ALICE);
    let mut remove_sql = Vec::new();
    for index in 0..=limits.gone {
        let key = format!("n{index}");
        assert_eq!(
            server.other(&operation(0, key.as_bytes(), Some(b"one"))),
            [1]
        );
        let scope = Scope::begin();
        assert_eq!(server.other(&operation(2, key.as_bytes(), None)), [1]);
        remove_sql.push(scope.counts().sqlite);
    }
    let floor = Ledger(store(&server).conn()).head().unwrap().floor;
    assert_eq!(floor, 2);
    let scope = Scope::begin();
    let whole = decoded(&server.request(&request(0, vec![])), limits);
    let whole_sql = scope.counts().sqlite;
    drop(scope);
    assert_eq!((whole.kind, whole.images.len()), (3, 0));
    let changes = decoded(&server.request(&request(floor, vec![])), limits);
    assert_eq!(
        (changes.kind, changes.images.len()),
        (0, usize::from(limits.gone))
    );
    assert!(changes.images.iter().all(|image| image.row.is_none()));

    println!(
        "other-writer removal: {} statements without eviction, {} with eviction; whole below floor: {whole_sql} statements",
        remove_sql[0],
        remove_sql.last().unwrap()
    );
}

#[test]
fn unchanged_write() {
    const ROW_LENGTH_FIELDS: usize = 2 * size_of::<u16>();
    let title = vec![b't'; TITLE_MAX];
    for row_size in [100, TITLE_MAX + BODY_MAX + ROW_LENGTH_FIELDS] {
        let body = vec![b'b'; row_size - title.len() - ROW_LENGTH_FIELDS];
        let mut server = server();
        assert_eq!(server.other(&operation(0, b"n", Some(&title))), [1]);
        assert_eq!(server.other(&operation(3, b"n", Some(&body))), [1]);

        let compare = Scope::begin();
        let projected = Ledger(store(&server).conn()).title(b"n").unwrap().unwrap();
        let compare_sql = compare.counts().sqlite;
        drop(compare);
        assert_eq!(projected, title);
        assert_eq!(compare_sql, 1);

        let written = store(&server).test_support_write_count(
            "_road2_notes",
            vec![],
            &["insert", "update", "delete"],
        );
        let position = Ledger(store(&server).conn()).head().unwrap().position;
        let bytes = request(position, vec![operation(1, b"n", Some(&title))]);
        let scope = Scope::begin();
        let reply = server.request(&bytes);
        let executed = scope.counts().sqlite;
        drop(scope);

        let answer = decoded(&reply, Limits::V1);
        assert_eq!(
            (answer.kind, answer.position, answer.frontier),
            (0, position + 1, 1)
        );
        assert_eq!(answer.outcomes.len(), 1);
        assert_eq!(answer.outcomes[0].refused, None);
        assert!(answer.images.is_empty());
        assert_eq!(written.load(Ordering::SeqCst), 0);
        let stamp: [u8; 8] = store(&server)
            .conn()
            .query_row(
                "SELECT position FROM _road2_notes WHERE key = X'6e'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(u64::from_be_bytes(stamp), position);

        println!(
            "{row_size} B row ({} B title, {} B body): {compare_sql} comparison statement, {} B projected, {executed} request statements, {} reply B, zero note writes",
            title.len(),
            body.len(),
            projected.len(),
            reply.len(),
        );
    }
}

#[derive(Debug)]
struct Btree {
    name: String,
    cells: i64,
    payload: i64,
    allocated: i64,
}

fn dbstat(conn: &Connection, pattern: &str) -> Vec<Btree> {
    conn.prepare(
        "SELECT name, SUM(ncell), SUM(payload), SUM(pgsize)
         FROM dbstat WHERE name GLOB ?1 GROUP BY name ORDER BY name",
    )
    .unwrap()
    .query_map([pattern], |r| {
        Ok(Btree {
            name: r.get(0)?,
            cells: r.get(1)?,
            payload: r.get(2)?,
            allocated: r.get(3)?,
        })
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn payload(stats: &[Btree], name: &str, cells: i64) -> i64 {
    let row = stats.iter().find(|row| row.name == name).unwrap();
    assert_eq!(row.cells, cells, "{name}");
    assert!(row.payload <= row.allocated, "{name}");
    row.payload
}

#[test]
fn stored_bytes() {
    let mut server = server();
    let stats = |server: &Server| dbstat(store(server).conn(), "_road2_*");
    let empty = stats(&server);
    println!("V2 empty with one registered installation: {empty:?}");
    assert_eq!(payload(&empty, "_road2_peers", 1), 69);
    assert_eq!(payload(&empty, "_road2_verdicts", 0), 0);

    let add = operation(0, b"n", Some(b"seeded"));
    let accepted = decoded(&server.request(&request(0, vec![add])), Limits::V1);
    let live = stats(&server);
    println!("V2 one accepted verdict and live row: {live:?}");
    assert_eq!(payload(&live, "_road2_verdicts", 1), 61);
    assert_eq!(payload(&live, "_road2_notes", 1), 20);
    assert_eq!(payload(&live, "_road2_notes_by_position", 1), 12);

    let ack = request_after(1, 1, 1, accepted.chain, vec![]);
    let scope = Scope::begin();
    let settled = decoded(&server.request(&ack), Limits::V1);
    let ack_sql = scope.counts().sqlite;
    drop(scope);
    assert_eq!(settled.acknowledged, 1);
    let acknowledged = stats(&server);
    println!("V2 after acknowledging the verdict ({ack_sql} statements): {acknowledged:?}");
    assert_eq!(payload(&acknowledged, "_road2_peers", 1), 69);
    assert_eq!(payload(&acknowledged, "_road2_verdicts", 0), 0);

    assert_eq!(server.other(&operation(2, b"n", None)), [1]);
    let gone = stats(&server);
    println!("V2 one remembered removal: {gone:?}");
    assert_eq!(payload(&gone, "_road2_notes", 1), 14);
    assert_eq!(payload(&gone, "_road2_notes_by_position", 1), 12);
    assert_eq!(payload(&gone, "_road2_removals_by_position", 1), 12);

    let malformed = request_after(2, 1, 1, accepted.chain, vec![vec![]]);
    let refused = decoded(&server.request(&malformed), Limits::V1);
    assert_eq!(refused.outcomes[0].refused, Some(4));
    let rejected = stats(&server);
    println!("V2 one retained malformed verdict: {rejected:?}");
    assert_eq!(payload(&rejected, "_road2_verdicts", 1), 62);

    // Use the existing v1 ledger for two shapes the SQL2 note fixture
    // never writes: a pre-decision installation and a v1 tombstone marker.
    let directory = Directory::new(&target());
    let mut v1 = AnyStore::open(&directory.0.join("ledger.sqlite")).unwrap();
    let tx = v1.transaction().unwrap();
    let ledger = tx.numbered().unwrap();
    ledger.initialize().unwrap();
    let peer = V1Peer(INCARNATION, ALICE);
    ledger
        .register(&ALICE, INCARNATION, &peer.origin())
        .unwrap();
    ledger.mark_change("n", 2).unwrap();
    ledger.set_cut(2).unwrap();
    tx.commit().unwrap();
    let v1_empty = v1.test_with_sqlite(|store| dbstat(store.conn(), "_road1_*"));
    println!("V1 fresh register and a removal marker at cut 2: {v1_empty:?}");
    assert_eq!(payload(&v1_empty, "_road1_installations", 1), 62);
    assert_eq!(payload(&v1_empty, "_road1_changes", 1), 5);
    assert_eq!(payload(&v1_empty, "_road1_changes_by_cut", 1), 5);

    let malformed = V1Entry::raw(1, peer.write_id(1), Vec::new(), peer.origin());
    let tx = v1.transaction().unwrap();
    let ledger = tx.numbered().unwrap();
    // V1 encodes a refusal in storage as its reason (malformed = 4) plus 2.
    let verdict = 4 + 2;
    ledger
        .record_write_id(&malformed.id, &malformed.digest, verdict)
        .unwrap();
    ledger
        .record(
            &ALICE,
            Decision {
                number: malformed.number,
                proof: Proof {
                    write_id: malformed.id,
                    digest: malformed.digest,
                    chain: malformed.chain,
                },
                cut: 3,
                verdict,
                image_key: None,
            },
        )
        .unwrap();
    ledger
        .set_frontier(
            &ALICE,
            Frontier {
                number: malformed.number,
                chain: malformed.chain,
                ack: 0,
            },
        )
        .unwrap();
    ledger.set_cut(3).unwrap();
    tx.commit().unwrap();
    let v1_refused = v1.test_with_sqlite(|store| dbstat(store.conn(), "_road1_*"));
    println!("V1 one retained malformed verdict: {v1_refused:?}");
    assert_eq!(payload(&v1_refused, "_road1_decisions", 1), 107);
    assert_eq!(payload(&v1_refused, "_road1_write_ids", 1), 53);
}
