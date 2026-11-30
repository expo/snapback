use std::time::Instant;

use notes_reference_compare::{
    check::hold_at,
    wire::{self, Limits, Reply, Request},
};

use super::{Server, Wire};
use crate::round_trips::Scope;

const INCARNATION: u64 = 5;
const ALICE: [u8; 16] = [1; 16];

#[test]
#[ignore = "50,000 SQLite calls with every stopped call committed"]
fn first_count() {
    let start = Instant::now();
    let passed = hold_at::<Server>(&[Limits::V1], 1, 50_000).unwrap_or_else(|failure| {
        panic!(
            "seed {}, {} calls before the first miss, field {}\n{}",
            failure.seed,
            failure.calls_until - 1,
            failure.field,
            failure.decoded,
        )
    });
    println!(
        "first count {passed:?} in {:.3}s",
        start.elapsed().as_secs_f64()
    );
}

fn operation(tag: u8, key: &[u8], text: Option<&[u8]>) -> Vec<u8> {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&u16::try_from(key.len()).unwrap().to_be_bytes());
    bytes.extend_from_slice(key);
    if let Some(text) = text {
        bytes.extend_from_slice(&u16::try_from(text.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(text);
    }
    bytes
}

fn request(base: u64, ops: Vec<Vec<u8>>) -> Vec<u8> {
    let chain = ops
        .iter()
        .fold(wire::chain0(&ALICE, INCARNATION), |chain, op| {
            wire::chain_next(&chain, op)
        });
    Request {
        incarnation: INCARNATION,
        installation: ALICE,
        base,
        acknowledged: 0,
        first: 1,
        chain,
        ops,
    }
    .encode()
}

fn server() -> Server {
    let mut server = Server::start(INCARNATION, Limits::V1, 0);
    server.register(ALICE);
    server
}

fn measured_request(server: &mut Server, label: &str, bytes: &[u8], kind: u8, images: usize) {
    let scope = Scope::begin();
    let reply = server.request(bytes);
    let sql = scope.counts().sqlite;
    let Reply::Response(reply_fields) = wire::read_reply(&reply, Limits::V1).1.unwrap() else {
        panic!("{label}: expected a response");
    };
    assert_eq!(reply_fields.kind, kind, "{label}");
    assert_eq!(reply_fields.images.len(), images, "{label}");
    println!(
        "{label}: {sql} SQLite statements, {} reply bytes",
        reply.len()
    );
}

#[test]
fn statement_counts() {
    let mut single = server();
    let add = operation(0, b"n", Some(b"one"));
    let input = request(0, vec![add.clone()]);
    measured_request(&mut single, "one action", &input, 0, 1);
    measured_request(&mut single, "same request replay", &input, 0, 1);
    measured_request(&mut server(), "nothing owed", &request(0, vec![]), 0, 0);

    let mut batch = server();
    let ops = (0..Limits::V1.run)
        .map(|n| operation(0, format!("n{n:03}").as_bytes(), Some(b"one")))
        .collect();
    measured_request(
        &mut batch,
        "RUN actions",
        &request(0, ops),
        0,
        usize::from(Limits::V1.run),
    );

    let mut refresh = server();
    for n in 0..10 {
        let key = format!("n{n:03}");
        assert_eq!(
            refresh.other(&operation(0, key.as_bytes(), Some(b"one"))),
            [1]
        );
    }
    measured_request(&mut refresh, "ten rows owed", &request(0, vec![]), 0, 10);

    let mut whole = server();
    // One more owed key than ROWS: one removed note, then ROWS live notes.
    assert_eq!(whole.other(&add), [1]);
    assert_eq!(whole.other(&operation(2, b"n", None)), [1]);
    for n in 0..Limits::V1.rows {
        let key = format!("n{n:03}");
        assert_eq!(
            whole.other(&operation(0, key.as_bytes(), Some(b"one"))),
            [1]
        );
    }
    measured_request(
        &mut whole,
        "whole",
        &request(0, vec![]),
        3,
        usize::from(Limits::V1.rows),
    );

    let mut writer = server();
    let scope = Scope::begin();
    assert_eq!(writer.other(&add), [1]);
    println!(
        "other writer add: {} SQLite statements, 1 reply byte",
        scope.counts().sqlite
    );
}
