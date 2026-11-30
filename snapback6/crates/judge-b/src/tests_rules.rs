//! One test per server rule of `WIRE.md`, named for the rule.

use crate::testutil::{
    INC, RunBuilder, Server, add, append, drive, enc_op, enc_request, enc_response, inst, remove,
    replace, wid,
};
use crate::{Judge, OtherSeen, Refusal, Seen};

fn pair() -> (Judge, Server) {
    let mut judge = Judge::new(INC);
    let mut server = Server::new(INC);
    judge.register(inst());
    server.register(inst());
    (judge, server)
}

// Packets: "a packet that fails any of these is a packet error"
#[test]
fn packets_truncated_request_is_packet_error() {
    let mut judge = Judge::new(INC);
    judge.register(inst());
    let req = enc_request(INC, inst(), 0, 0, &[]);
    let truncated = &req[..req.len() - 1];
    assert!(
        judge
            .request(truncated, Seen::Refused(Refusal::PacketError))
            .is_ok()
    );
    assert!(
        judge
            .request(truncated, Seen::Refused(Refusal::WrongPeer))
            .is_err()
    );
}

// Rule 1: "A request from another incarnation or an unregistered
// installation is refused as a wrong peer and changes nothing."
#[test]
fn rule1_peers_wrong_peer_refused() {
    let mut judge = Judge::new(INC);
    let unregistered = enc_request(INC, inst(), 0, 0, &[]);
    assert!(
        judge
            .request(&unregistered, Seen::Refused(Refusal::WrongPeer))
            .is_ok()
    );
    judge.register(inst());
    let wrong_inc = enc_request(INC + 1, inst(), 0, 0, &[]);
    assert!(
        judge
            .request(&wrong_inc, Seen::Refused(Refusal::WrongPeer))
            .is_ok()
    );
    assert!(
        judge
            .request(&wrong_inc, Seen::Refused(Refusal::PacketError))
            .is_err()
    );
}

// Rule 2: "A request whose base is above the latest cut, or whose
// acknowledgement is above that installation's decided frontier or above
// the request's base, is refused as a wrong base and changes nothing."
#[test]
fn rule2_base_and_acknowledgement() {
    let (mut judge, mut server) = pair();
    let ack_too_high = enc_request(INC, inst(), 0, 1, &[]);
    drive(&mut judge, &mut server, &ack_too_high);
    assert!(
        judge
            .request(&ack_too_high, Seen::Refused(Refusal::WrongBase))
            .is_ok()
    );
    // Base above the latest cut once cut 0 is the latest known value.
    let base_too_high = enc_request(INC, inst(), 9, 0, &[]);
    assert!(
        judge
            .request(&base_too_high, Seen::Refused(Refusal::WrongBase))
            .is_ok()
    );
}

// Rule 3: "If it is above the frontier plus one, or the numbers are not
// consecutive, the reply is a gap."
#[test]
fn rule3_run_gap() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let _s1 = b.sub(wid(1), add("a", "t"));
    let s2 = b.sub(wid(2), add("b", "t"));
    // First number 2 from a fresh server: a gap.
    let req = enc_request(INC, inst(), 0, 0, &[s2]);
    drive(&mut judge, &mut server, &req);
}

// Rule 3: "Each submission's digest must be the digest of its write ID
// and operation bytes ... Any failure is a chain mismatch."
#[test]
fn rule3_run_chain_mismatch_and_zero_number() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let mut s1 = b.sub(wid(1), add("a", "t"));
    s1[20] ^= 0xFF; // a digest byte
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    drive(&mut judge, &mut server, &req);

    // "A run's first number is not zero (a packet error)."
    let mut b2 = RunBuilder::new(INC, &inst());
    let mut zero = b2.sub(wid(9), add("z", "t"));
    zero[0..8].copy_from_slice(&0u64.to_be_bytes());
    let req = enc_request(INC, inst(), 0, 0, &[zero]);
    assert!(
        judge
            .request(&req, Seen::Refused(Refusal::PacketError))
            .is_ok()
    );
}

// Rule 4: "If the outcomes or images the reply would owe exceed their
// envelope, the exchange refuses with too many changes before changing
// anything."
#[test]
fn rule4_bounds_too_many_changes() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    // Three batches of 50 decide 150 numbers, ack still 0. Appends to a
    // missing note are refused (rule 6 reason 2) and owe no images, so
    // the outcome envelope is the one that binds below.
    for batch in 0..3u64 {
        let mut subs = Vec::new();
        for i in 0..50u64 {
            let n = batch * 50 + i;
            subs.push(b.sub(wid(n as u8), append("ghost", "x")));
        }
        let req = enc_request(INC, inst(), batch * 50, 0, &subs);
        drive(&mut judge, &mut server, &req);
    }
    // A fourth batch would owe 200 outcomes: too many changes.
    let mut subs = Vec::new();
    for i in 150..200u64 {
        subs.push(b.sub(wid(i as u8), append("ghost", "x")));
    }
    let req = enc_request(INC, inst(), 150, 0, &subs);
    drive(&mut judge, &mut server, &req); // honest server refuses TMC
    // Acknowledging 150 (rule 5) makes the same batch fit.
    let ack_req = enc_request(INC, inst(), 150, 150, &[]);
    drive(&mut judge, &mut server, &ack_req);
    let req = enc_request(INC, inst(), 150, 150, &subs);
    drive(&mut judge, &mut server, &req);
}

// Rule 5: "The stored acknowledgement becomes the larger of the stored
// one and the request's."
#[test]
fn rule5_acknowledgement_collects_outcomes() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let s1 = b.sub(wid(1), add("a", "t"));
    let s2 = b.sub(wid(2), add("b", "t"));
    let req = enc_request(INC, inst(), 0, 0, &[s1.clone(), s2]);
    drive(&mut judge, &mut server, &req);
    // Ack both: no outcomes owed now.
    let req = enc_request(INC, inst(), 2, 2, &[]);
    drive(&mut judge, &mut server, &req);
    // Rule 8: "the verdict of every number at or below it presented
    // again" is owed; the honest server carries outcome 1 again.
    let req = enc_request(INC, inst(), 2, 2, &[s1]);
    drive(&mut judge, &mut server, &req);
}

// Rule 6: "Fresh numbers are decided in number order ... Otherwise the
// operation is evaluated."
#[test]
fn rule6_deciding_reasons_and_effects() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let subs = vec![
        b.sub(wid(1), add("a", "hello")),
        b.sub(wid(2), add("a", "again")), // ID already exists (3)
        b.sub(wid(3), append("missing", "x")), // missing note (2)
        b.sub(wid(4), add("c", &"x".repeat(65))), // title too long (1)
        b.sub(wid(5), append("a", &"y".repeat(200))), // body 200, ok
        b.sub(wid(6), append("a", &"z".repeat(100))), // body 300: too long (6)
        b.sub(wid(7), replace("a", "new title")),
        b.sub(wid(8), remove("a")),
        b.sub(wid(9), remove("a")), // missing note (2)
    ];
    let req = enc_request(INC, inst(), 0, 0, &subs);
    drive(&mut judge, &mut server, &req);
    assert_eq!(server.row(b"a"), None);
}

// Rule 6: "if the server has decided that write ID before with the same
// digest, the number gets the recorded verdict ... and nothing is
// evaluated again; with another digest it is refused as a write ID
// conflict"
#[test]
fn rule6_write_id_replay_and_conflict() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let subs = vec![
        b.sub(wid(1), add("a", "t")),
        b.sub(wid(42), append("a", "abc")),
        // Same write ID and operation at a new number: replayed, the
        // append is not applied twice.
        b.sub(wid(42), append("a", "abc")),
        // Same write ID, another operation: write ID conflict (5).
        b.sub(wid(42), append("a", "xyz")),
    ];
    let req = enc_request(INC, inst(), 0, 0, &subs);
    drive(&mut judge, &mut server, &req);
    assert_eq!(
        server.row(b"a"),
        Some((b"t".to_vec(), b"abc".to_vec())),
        "a replayed append must not be evaluated again"
    );
}

// Packets + rule 6: "A submission with a readable envelope and a valid
// digest but an invalid operation payload is decided as a refusal
// (malformed operation), not a packet error."
#[test]
fn rule6_malformed_operation_is_a_refusal() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let bad_op = vec![9u8, 0, 1, b'x']; // tag 9 is not an operation
    let s1 = b.sub(wid(1), bad_op);
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    drive(&mut judge, &mut server, &req);
    assert!(
        judge
            .request(&req, Seen::Refused(Refusal::PacketError))
            .is_err()
    );
}

// Rule 7: "A change by another writer with an empty or overlong ID is a
// packet error; otherwise its refusal reasons are those of rule 6. A
// change that is not refused advances the cut, even when it changes no
// row."
#[test]
fn rule7_the_other_writer() {
    let (mut judge, mut server) = pair();
    let op = add("x", "from other");
    let seen = server.other(&op);
    assert!(judge.other(&op, seen).is_ok());
    // The other writer's row is owed as an image from base 0.
    let req = enc_request(INC, inst(), 0, 0, &[]);
    drive(&mut judge, &mut server, &req);

    let empty_id = enc_op(0, b"", b"t");
    assert_eq!(server.other(&empty_id), OtherSeen::PacketError);
    assert!(judge.other(&empty_id, OtherSeen::PacketError).is_ok());
    assert!(judge.other(&empty_id, OtherSeen::Done).is_err());

    let missing = append("ghost", "boo");
    assert_eq!(server.other(&missing), OtherSeen::Refused(2));
    assert!(judge.other(&missing, OtherSeen::Refused(2)).is_ok());
}

// Rule 8: "It carries the outcome of every decided number above the
// stored acknowledgement ... it may carry further true outcomes for
// numbers already decided" and extra true images.
#[test]
fn rule8_reply_extra_true_images_and_outcomes() {
    let mut judge = Judge::new(INC);
    judge.register(inst());
    let mut b = RunBuilder::new(INC, &inst());
    let s1 = b.sub(wid(1), add("a", "t1"));
    let chain1 = b.chain;
    let req1 = enc_request(INC, inst(), 0, 0, &[s1]);
    let resp1 = enc_response(
        0,
        INC,
        inst(),
        0,
        5,
        1,
        chain1,
        &[(b"a".to_vec(), Some((b"t1".to_vec(), Vec::new())))],
        &[(1, 2, None)],
    );
    assert!(judge.request(&req1, Seen::Response(&resp1)).is_ok());

    let s2 = b.sub(wid(2), add("b", "t2"));
    let req2 = enc_request(INC, inst(), 5, 1, &[s2]);
    // Extra (true) image for "a" and extra (true) outcome for number 1:
    // both are choices rule 8 allows.
    let resp2 = enc_response(
        0,
        INC,
        inst(),
        5,
        9,
        2,
        b.chain,
        &[
            (b"a".to_vec(), Some((b"t1".to_vec(), Vec::new()))),
            (b"b".to_vec(), Some((b"t2".to_vec(), Vec::new()))),
        ],
        &[(1, 2, None), (2, 2, None)],
    );
    assert!(judge.request(&req2, Seen::Response(&resp2)).is_ok());
}

// Rule 8: "The write bit must be set when the decision changed the key's
// image and may be set when it did not; when it is set the reply carries
// that key's image."
#[test]
fn rule8_write_bit_may_be_set_without_change() {
    let mut judge = Judge::new(INC);
    judge.register(inst());
    let mut b = RunBuilder::new(INC, &inst());
    let s1 = b.sub(wid(1), add("a", "same"));
    let chain1 = b.chain;
    let req1 = enc_request(INC, inst(), 0, 0, &[s1]);
    let resp1 = enc_response(
        0,
        INC,
        inst(),
        0,
        3,
        1,
        chain1,
        &[(b"a".to_vec(), Some((b"same".to_vec(), Vec::new())))],
        &[(1, 2, None)],
    );
    assert!(judge.request(&req1, Seen::Response(&resp1)).is_ok());
    // Replace with the same title changes no image; bit set anyway, with
    // the key's image carried: allowed.
    let s2 = b.sub(wid(2), replace("a", "same"));
    let req2 = enc_request(INC, inst(), 3, 1, &[s2]);
    let resp2 = enc_response(
        0,
        INC,
        inst(),
        3,
        4,
        2,
        b.chain,
        &[(b"a".to_vec(), Some((b"same".to_vec(), Vec::new())))],
        &[(2, 2, None)],
    );
    assert!(judge.request(&req2, Seen::Response(&resp2)).is_ok());
}

// Rule 9: "A restart loses no decision, verdict, write ID record or
// acknowledgement." Also the stopped-exchange record: after `Stopped`
// and a restart, both "applied" and "not applied" futures stay legal.
#[test]
fn rule9_restart_and_stopped_exchange() {
    // Future A: the stopped request was applied before the restart.
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let s1 = b.sub(wid(1), add("a", "t"));
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    let _lost = server.handle(&req); // server applied it, reply lost
    assert!(judge.request(&req, Seen::Stopped).is_ok());
    judge.restart();
    let probe = enc_request(INC, inst(), 0, 0, &[]);
    drive(&mut judge, &mut server, &probe);

    // Future B: the stopped request was never applied.
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let s1 = b.sub(wid(1), add("a", "t"));
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    assert!(judge.request(&req, Seen::Stopped).is_ok());
    judge.restart();
    let probe = enc_request(INC, inst(), 0, 0, &[]);
    drive(&mut judge, &mut server, &probe);
    // And the original request can still be delivered afterwards.
    drive(&mut judge, &mut server, &req);
}
