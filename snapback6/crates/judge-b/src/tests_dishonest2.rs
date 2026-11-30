//! More dishonest variations (rule 9 and the packet rules), split from
//! `tests_dishonest.rs` to keep each file under 500 lines.

use crate::packet::{MAX_PACKET, initial_chain};
use crate::testutil::{INC, RunBuilder, add, enc_request, enc_response, inst, wid};
use crate::{Judge, Seen};

fn fresh() -> (Judge, RunBuilder) {
    let mut judge = Judge::new(INC);
    judge.register(inst());
    (judge, RunBuilder::new(INC, &inst()))
}

/// A judge that has accepted one `add("a", "t1")` at served cut 5.
fn with_one_add() -> (Judge, RunBuilder) {
    let (mut judge, mut b) = fresh();
    let s1 = b.sub(wid(1), add("a", "t1"));
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    let resp = enc_response(
        0,
        INC,
        inst(),
        0,
        5,
        1,
        b.chain,
        &[(b"a".to_vec(), Some((b"t1".to_vec(), Vec::new())))],
        &[(1, 2, None)],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_ok());
    (judge, b)
}

#[test]
fn dishonest_rule9_restart_forgets_decision() {
    let (mut judge, b) = with_one_add();
    judge.restart();
    let req = enc_request(INC, inst(), 0, 0, &[]);
    // A reply as if nothing was ever decided: rule 9 forbids the loss.
    let resp = enc_response(
        0,
        INC,
        inst(),
        0,
        0,
        0,
        initial_chain(&inst(), INC),
        &[],
        &[],
    );
    let _ = b;
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_packets_outcomes_not_increasing() {
    let (mut judge, mut b) = fresh();
    let s1 = b.sub(wid(1), add("a", "t1"));
    let s2 = b.sub(wid(2), add("b", "t2"));
    let req = enc_request(INC, inst(), 0, 0, &[s1, s2]);
    let resp = enc_response(
        0,
        INC,
        inst(),
        0,
        5,
        2,
        b.chain,
        &[
            (b"a".to_vec(), Some((b"t1".to_vec(), Vec::new()))),
            (b"b".to_vec(), Some((b"t2".to_vec(), Vec::new()))),
        ],
        &[(2, 2, None), (1, 2, None)], // not strictly increasing
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_packets_oversize_response() {
    let (mut judge, _b) = fresh();
    let req = enc_request(INC, inst(), 0, 0, &[]);
    let resp = vec![2u8; MAX_PACKET + 1];
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}
