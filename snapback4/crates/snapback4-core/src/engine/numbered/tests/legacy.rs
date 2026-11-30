use super::*;
use crate::{
    Context, Value, WriteState,
    round_trips::Scope,
    rows::{Bounds, Dir},
};
use std::collections::BTreeMap;

#[test]
#[ignore = "writes stopped stores for the numbered legacy HTTP byte check"]
fn prepare_numbered_legacy_http_fixtures() {
    let directory = PathBuf::from(std::env::var_os("SB6REAL1_LEGACY_FIXTURE").unwrap());
    let empty = directory.join("empty");
    fs::create_dir(&empty).unwrap();
    drop(create_engine(&empty.join(STORE_FILE)));
    let legacy = directory.join("legacy");
    let numbered = directory.join("numbered");
    restore::stopped_copy(&empty, &legacy);
    restore::stopped_copy(&empty, &numbered);
    let numbered = numbered.join(STORE_FILE);
    let witness = directory.join(WITNESS_FILE);
    let engine = Engine::open_at(AnyStore::open(&numbered).unwrap(), program::NOW).unwrap();
    let server = Server::create(engine, &witness, INCARNATION, ALICE).unwrap();
    let mut doors = RealDoors::from_server(server, numbered, witness);
    let mut model = Model::new(INCARNATION, ALICE);
    let entry = submission(1, chain_start(ALICE, INCARNATION), add("n", "seeded"));
    judged(&mut model, &mut doors, &packet(ALICE, 0, [entry]));
    let tx = doors
        .server()
        .engine
        .store_mut()
        .read_transaction()
        .unwrap();
    let rows = crate::Rows::scan(
        &tx,
        "notes",
        "byWireKey",
        &[Value::String("n".into())],
        &Bounds::default(),
        Dir::Asc,
        1,
    )
    .unwrap();
    let id = rows[0].0.field("id").unwrap().as_str().unwrap().to_owned();
    tx.rollback().unwrap();

    let mut engine = Engine::open_at(
        AnyStore::open(&legacy.join(STORE_FILE)).unwrap(),
        program::NOW,
    )
    .unwrap();
    let args = BTreeMap::from([
        ("key".into(), Value::String("n".into())),
        ("title".into(), Value::String("seeded".into())),
        ("bytes".into(), Value::Int(6)),
    ]);
    let result = engine
        .mutate(
            "addNote",
            None,
            Context::new("alice", args).at(program::NOW).with_ids([id]),
        )
        .unwrap();
    assert!(matches!(
        result.state,
        WriteState::Sent {
            seq: 1,
            result: Value::Bool(true)
        }
    ));
}

#[test]
fn numbered_cost_sample() {
    let directory = Directory::new();
    let mut doors = RealDoors::at(&directory);
    let mut model = Model::new(INCARNATION, ALICE);
    let one = submission(1, chain_start(ALICE, INCARNATION), add("n", "one"));
    let two = submission(2, one.chain, replace("n", "two"));
    let three = submission(3, two.chain, append("n", "body"));
    let run = packet(ALICE, 0, [one, two, three]);
    for (label, input) in [
        ("three-decision send", run.clone()),
        ("same send replay", run),
        ("read with one image", packet(ALICE, 0, [])),
        ("read at head", packet(ALICE, 3, [])),
    ] {
        let sql = Scope::begin();
        judged(&mut model, &mut doors, &input);
        eprintln!("{label}: {} SQL statements", sql.counts().sqlite);
    }
    doors.server().engine.store().test_with_sqlite(|store| {
        let mut query = store
            .test_support_conn()
            .prepare(
                "SELECT name, SUM(ncell), SUM(payload), SUM(pgsize)
             FROM dbstat WHERE name GLOB '_road1_*' GROUP BY name ORDER BY name",
            )
            .unwrap();
        let stats = query
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        eprintln!("numbered SQLite dbstat (name, cells, payload bytes, page bytes): {stats:?}");
        assert_eq!(
            stats
                .iter()
                .find(|stat| stat.0 == "_road1_decisions")
                .unwrap()
                .1,
            3
        );
    });
}
