use std::time::Instant;

use notes_reference_compare::{
    check::{DEFAULT_BUDGET, Stopped, hold_at},
    wire::{self, Limits, Reply, Request, Response},
};

use super::{Server, Wire};
use crate::round_trips::Scope;

const INCARNATION: u64 = 5;
const ALICE: [u8; 16] = [1; 16];

mod bounds;
mod measurements;

#[test]
#[ignore = "50,000 SQLite calls with every stopped call committed"]
fn first_count() {
    held::<true>(Limits::V1, 1, 50_000);
}

#[test]
#[ignore = "1,200,000 SQLite calls with both stopped-call outcomes"]
fn three_limits() {
    for seed in [1, 1_001] {
        for limits in Limits::PAGE {
            held::<false>(limits, seed, 200_000);
        }
    }
}

#[test]
#[ignore = "the comparison checker default budget, 6,000,000 SQLite calls"]
fn default_budget() {
    for limits in Limits::PAGE {
        held::<false>(limits, 1, DEFAULT_BUDGET);
    }
}

fn held<const COMMIT_ONLY: bool>(limits: Limits, seed: u64, budget: usize) {
    let start = Instant::now();
    let passed =
        hold_at::<Server<COMMIT_ONLY>>(&[limits], seed, budget).unwrap_or_else(|failure| {
            panic!(
                "{limits:?}, seed {}, {} calls before the first miss, field {}\n{}",
                failure.seed,
                failure.calls_until - 1,
                failure.field,
                failure.decoded,
            )
        });
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "seed {seed} {passed:?} in {elapsed:.3}s ({:.0} calls/s)",
        budget as f64 / elapsed,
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
    request_after(base, 0, 0, wire::chain0(&ALICE, INCARNATION), ops)
}

fn request_after(
    base: u64,
    acknowledged: u64,
    predecessor: u64,
    chain: [u8; 32],
    ops: Vec<Vec<u8>>,
) -> Vec<u8> {
    let chain = ops
        .iter()
        .fold(chain, |chain, op| wire::chain_next(&chain, op));
    Request {
        incarnation: INCARNATION,
        installation: ALICE,
        base,
        acknowledged,
        first: predecessor + 1,
        chain,
        ops,
    }
    .encode()
}

fn server() -> Server {
    let mut server = Server::<false>::start(INCARNATION, Limits::V1, 0);
    server.register(ALICE);
    server
}

fn decoded(reply: &[u8], limits: Limits) -> Response {
    let Reply::Response(response) = wire::read_reply(reply, limits).1.unwrap() else {
        panic!("expected a response, got {reply:?}");
    };
    response
}

#[test]
fn stopped_calls_commit_or_roll_back_the_whole_transaction() {
    for choice in [0, 1] {
        let commit = choice == 0;
        let limits = Limits::SEARCH;
        let mut server = Server::<false>::start(INCARNATION, limits, 0);
        server.register(ALICE);
        let initial = request(0, vec![operation(0, b"n", Some(b"one"))]);
        let first = decoded(&server.request(&initial), limits);
        let edit = request_after(
            1,
            1,
            1,
            first.chain,
            vec![
                operation(1, b"n", Some(b"two")),
                operation(3, b"n", Some(b"body")),
            ],
        );
        server.stopped(Stopped::Request(&edit), choice);
        let after = decoded(&server.request(&initial), limits);
        if commit {
            assert_eq!(
                (
                    after.kind,
                    after.position,
                    after.frontier,
                    after.acknowledged
                ),
                (4, 3, 3, 1)
            );
            assert!(after.images.is_empty() && after.outcomes.is_empty());
        } else {
            assert_eq!(after, first);
        }

        let probe = request_after(1, 0, 1, first.chain, vec![]);
        let after = decoded(&server.request(&probe), limits);
        if commit {
            let (title, body) = after.images[0].row.as_ref().unwrap();
            assert_eq!(title, b"two");
            assert_eq!(body, b"body");
            assert_eq!(
                after.outcomes.iter().map(|o| o.number).collect::<Vec<_>>(),
                [2, 3]
            );
        } else {
            assert!(after.images.is_empty());
            assert_eq!(after.outcomes.len(), 1);
        }

        let remove = operation(2, b"n", None);
        server.stopped(Stopped::Other(&remove), choice);
        let probe = request_after(after.position, 0, after.frontier, after.chain, vec![]);
        let removed = decoded(&server.request(&probe), limits);
        assert_eq!(removed.position, after.position + u64::from(commit));
        if commit {
            assert_eq!(removed.images.len(), 1);
            assert_eq!(removed.images[0].key, b"n");
            assert!(removed.images[0].row.is_none());
        } else {
            assert!(removed.images.is_empty());
        }
    }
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

    let mut eq1 = server();
    let three = request(
        0,
        vec![
            add.clone(),
            operation(1, b"n", Some(b"two")),
            operation(3, b"n", Some(b"body")),
        ],
    );
    measured_request(&mut eq1, "EQ1 three decisions", &three, 0, 1);
    measured_request(&mut eq1, "EQ1 three-decision replay", &three, 0, 1);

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
