//! Dishonest variations of the honest server: one rule bent each, named
//! for the rule it bends. The judge must refuse every one.

use crate::packet::initial_chain;
use crate::testutil::{INC, RunBuilder, add, append, enc_op, enc_request, enc_response, inst, wid};
use crate::{Judge, OtherSeen, Refusal, Seen};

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
fn dishonest_rule1_sync_for_wrong_peer() {
    let (mut judge, _b) = fresh();
    let req = enc_request(INC + 1, inst(), 0, 0, &[]);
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
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule1_wrong_peer_called_packet_error() {
    let (mut judge, _b) = fresh();
    let req = enc_request(INC + 1, inst(), 0, 0, &[]);
    assert!(
        judge
            .request(&req, Seen::Refused(Refusal::PacketError))
            .is_err()
    );
}

#[test]
fn dishonest_rule2_bad_ack_answered_sync() {
    let (mut judge, _b) = fresh();
    let req = enc_request(INC, inst(), 0, 5, &[]);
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
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule2_cut_value_reused_for_new_snapshot() {
    let (mut judge, mut b) = with_one_add();
    let s2 = b.sub(wid(2), add("b", "t2"));
    let req = enc_request(INC, inst(), 5, 1, &[s2]);
    // Served 5 again, but a decision intervened: "a repeated cut names
    // the same snapshot".
    let resp = enc_response(
        0,
        INC,
        inst(),
        5,
        5,
        2,
        b.chain,
        &[(b"b".to_vec(), Some((b"t2".to_vec(), Vec::new())))],
        &[(2, 2, None)],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule3_gap_answered_sync() {
    let (mut judge, mut b) = fresh();
    let _s1 = b.sub(wid(1), add("a", "t"));
    let s2 = b.sub(wid(2), add("b", "t"));
    let req = enc_request(INC, inst(), 0, 0, &[s2]);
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
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule3_gap_reply_with_wrong_frontier() {
    let (mut judge, mut b) = fresh();
    let _s1 = b.sub(wid(1), add("a", "t"));
    let s2 = b.sub(wid(2), add("b", "t"));
    let req = enc_request(INC, inst(), 0, 0, &[s2]);
    // "A gap or mismatch returns the current cut, frontier and chain":
    // frontier is still 0, not 2.
    let resp = enc_response(
        1,
        INC,
        inst(),
        0,
        2,
        2,
        initial_chain(&inst(), INC),
        &[],
        &[],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule3_bad_digest_answered_sync() {
    let (mut judge, mut b) = fresh();
    let mut s1 = b.sub(wid(1), add("a", "t1"));
    s1[20] ^= 0xFF;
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
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule3_mismatch_carrying_outcomes() {
    let (mut judge, mut b) = fresh();
    let mut s1 = b.sub(wid(1), add("a", "t1"));
    s1[20] ^= 0xFF;
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    // Packets: "a gap or mismatch carries no images and no outcomes".
    let resp = enc_response(
        2,
        INC,
        inst(),
        0,
        1,
        1,
        initial_chain(&inst(), INC),
        &[],
        &[(1, 3, Some(4))],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule4_too_many_changes_when_it_fits() {
    let (mut judge, mut b) = fresh();
    let s1 = b.sub(wid(1), add("a", "t1"));
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    assert!(
        judge
            .request(&req, Seen::Refused(Refusal::TooManyChanges))
            .is_err()
    );
}

#[test]
fn dishonest_rule4_sync_when_images_overflow() {
    let (mut judge, _b) = fresh();
    let mut server = crate::testutil::Server::new(INC);
    server.register(inst());
    for i in 0..129 {
        let op = add(&format!("k{i:03}"), "t");
        let seen = server.other(&op);
        assert!(judge.other(&op, seen).is_ok());
    }
    let req = enc_request(INC, inst(), 0, 0, &[]);
    // Any sync packet here bends rule 4: 129 images are owed from base 0.
    let resp = enc_response(
        0,
        INC,
        inst(),
        0,
        129,
        0,
        initial_chain(&inst(), INC),
        &[],
        &[],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule5_represented_verdict_omitted() {
    let (mut judge, mut b) = fresh();
    let s1 = b.sub(wid(1), add("a", "t1"));
    let req = enc_request(INC, inst(), 0, 0, std::slice::from_ref(&s1));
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
    // Acknowledge 1, then present number 1 again: rule 8 owes "the
    // verdict of every number at or below it presented again".
    let req2 = enc_request(INC, inst(), 5, 1, &[s1]);
    let resp2 = enc_response(0, INC, inst(), 5, 5, 1, b.chain, &[], &[]);
    assert!(judge.request(&req2, Seen::Response(&resp2)).is_err());
}

#[test]
fn dishonest_rule6_wrong_refusal_reason() {
    let (mut judge, mut b) = with_one_add();
    let s2 = b.sub(wid(2), add("a", "again")); // true reason: exists (3)
    let req = enc_request(INC, inst(), 5, 1, &[s2]);
    let resp = enc_response(
        0,
        INC,
        inst(),
        5,
        6,
        2,
        b.chain,
        &[],
        &[(2, 3, Some(2))], // claims missing note
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule6_write_id_conflict_accepted() {
    let (mut judge, mut b) = with_one_add();
    // wid(1) already decided `add("a", "t1")`; a different operation
    // under the same write ID must be refused write ID conflict (5).
    let s2 = b.sub(wid(1), add("b", "t2"));
    let req = enc_request(INC, inst(), 5, 1, &[s2]);
    let resp = enc_response(
        0,
        INC,
        inst(),
        5,
        6,
        2,
        b.chain,
        &[(b"b".to_vec(), Some((b"t2".to_vec(), Vec::new())))],
        &[(2, 2, None)],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule6_malformed_operation_accepted() {
    let (mut judge, mut b) = fresh();
    let s1 = b.sub(wid(1), vec![9u8, 0, 1, b'x']);
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    let resp = enc_response(0, INC, inst(), 0, 5, 1, b.chain, &[], &[(1, 1, None)]);
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule6_replay_reevaluated_append() {
    let (mut judge, mut b) = fresh();
    let s1 = b.sub(wid(1), add("a", "t"));
    let s2 = b.sub(wid(9), append("a", "abc"));
    let chain2 = b.chain;
    let req = enc_request(INC, inst(), 0, 0, &[s1, s2]);
    let resp = enc_response(
        0,
        INC,
        inst(),
        0,
        5,
        2,
        chain2,
        &[(b"a".to_vec(), Some((b"t".to_vec(), b"abc".to_vec())))],
        &[(1, 2, None), (2, 2, None)],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_ok());
    // Replay of the same append (same write ID): the body must stay
    // "abc", so an image showing "abcabc" is untrue.
    let s3 = b.sub(wid(9), append("a", "abc"));
    let req = enc_request(INC, inst(), 5, 2, &[s3]);
    let resp = enc_response(
        0,
        INC,
        inst(),
        5,
        6,
        3,
        b.chain,
        &[(b"a".to_vec(), Some((b"t".to_vec(), b"abcabc".to_vec())))],
        &[(3, 2, None)],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule7_empty_id_done() {
    let (mut judge, _b) = fresh();
    let op = enc_op(0, b"", b"t");
    assert!(judge.other(&op, OtherSeen::Done).is_err());
}

#[test]
fn dishonest_rule7_missing_note_done() {
    let (mut judge, _b) = fresh();
    let op = append("ghost", "boo");
    assert!(judge.other(&op, OtherSeen::Done).is_err());
}

#[test]
fn dishonest_rule7_write_id_conflict_reason() {
    let (mut judge, _b) = fresh();
    let op = append("ghost", "boo");
    // The other writer has no write ID; reason 5 can never be true.
    assert!(judge.other(&op, OtherSeen::Refused(5)).is_err());
}

#[test]
fn dishonest_rule8_missing_owed_outcome() {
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
        &[],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule8_write_bit_without_image() {
    let (mut judge, mut b) = fresh();
    let s1 = b.sub(wid(1), add("a", "t1"));
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    let resp = enc_response(0, INC, inst(), 0, 5, 1, b.chain, &[], &[(1, 2, None)]);
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule8_write_bit_missing_for_changed_image() {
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
        &[(1, 1, None)], // the add changed the image; the bit must be set
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule8_untrue_image() {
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
        &[(b"a".to_vec(), Some((b"WRONG".to_vec(), Vec::new())))],
        &[(1, 2, None)],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule8_wrong_frontier() {
    let (mut judge, mut b) = fresh();
    let s1 = b.sub(wid(1), add("a", "t1"));
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    let resp = enc_response(
        0,
        INC,
        inst(),
        0,
        7,
        7,
        b.chain,
        &[(b"a".to_vec(), Some((b"t1".to_vec(), Vec::new())))],
        &[(1, 2, None)],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

#[test]
fn dishonest_rule8_wrong_chain() {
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
        [0u8; 32],
        &[(b"a".to_vec(), Some((b"t1".to_vec(), Vec::new())))],
        &[(1, 2, None)],
    );
    assert!(judge.request(&req, Seen::Response(&resp)).is_err());
}

// Rule 9 and packet-shape variations live in `tests_dishonest2.rs`.
