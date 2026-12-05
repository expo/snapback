//! A test at each bound the server's door meets, and one past it.

use crate::packet::MAX_PACKET;
use crate::testutil::{
    INC, RunBuilder, Server, add, append, drive, enc_op, enc_request, inst, wid,
};
use crate::{Judge, OtherSeen, Refusal, Seen};

fn pair() -> (Judge, Server) {
    let mut judge = Judge::new(INC);
    let mut server = Server::new(INC);
    judge.register(inst());
    server.register(inst());
    (judge, server)
}

// Packets: "A packet is at most 512 KiB"; "both receivers refuse a packet
// of more than 512 KiB".
#[test]
fn bound_packet_512_kib() {
    let mut judge = Judge::new(INC);
    judge.register(inst());
    let at = vec![1u8; MAX_PACKET];
    assert!(
        judge
            .request(&at, Seen::Refused(Refusal::PacketError))
            .is_ok()
    );
    let over = vec![1u8; MAX_PACKET + 1];
    assert!(
        judge
            .request(&over, Seen::Refused(Refusal::PacketError))
            .is_ok()
    );
    assert!(
        judge
            .request(&over, Seen::Refused(Refusal::WrongPeer))
            .is_err()
    );
}

// Request: "submission count (<=64)"; rule 4: "A legal request of 64
// submissions goes through the same door as any other."
#[test]
fn bound_submission_count_64() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let subs: Vec<Vec<u8>> = (0..64u64)
        .map(|i| b.sub(wid(i as u8), add(&format!("n{i}"), "t")))
        .collect();
    let req = enc_request(INC, inst(), 0, 0, &subs);
    drive(&mut judge, &mut server, &req);

    // 65 submissions: a packet error.
    let (mut judge, _server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let subs: Vec<Vec<u8>> = (0..65u64)
        .map(|i| b.sub(wid(i as u8), add(&format!("n{i}"), "t")))
        .collect();
    let req = enc_request(INC, inst(), 0, 0, &subs);
    assert!(
        judge
            .request(&req, Seen::Refused(Refusal::PacketError))
            .is_ok()
    );
}

// Submission: "operation byte length (<=4,229)". At the bound: ID 128 B
// and title 4,096 B is a legal packet whose title is refused as too
// long; one byte past is a packet error.
#[test]
fn bound_operation_length_4229() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let id = vec![b'i'; 128];
    let op = enc_op(0, &id, &vec![b't'; 4096]);
    assert_eq!(op.len(), 4229);
    let s1 = b.sub(wid(1), op);
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    drive(&mut judge, &mut server, &req); // sync refusal: title too long

    let (mut judge, _s) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let op = enc_op(0, &id, &vec![b't'; 4097]);
    assert_eq!(op.len(), 4230);
    let s1 = b.sub(wid(1), op);
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    assert!(
        judge
            .request(&req, Seen::Refused(Refusal::PacketError))
            .is_ok()
    );
}

// Operation: "nonempty ID (<=128 B)". Inside a submission a 129-byte ID
// is malformed operation; for the other writer it is a packet error.
#[test]
fn bound_id_length_128() {
    let (mut judge, mut server) = pair();
    let id128 = "i".repeat(128);
    let op = enc_op(0, id128.as_bytes(), b"t");
    let seen = server.other(&op);
    assert!(judge.other(&op, seen).is_ok());

    let id129 = "i".repeat(129);
    let op = enc_op(0, id129.as_bytes(), b"t");
    assert_eq!(server.other(&op), OtherSeen::PacketError);
    assert!(judge.other(&op, OtherSeen::PacketError).is_ok());

    // The same ID inside a submission: decided refused (malformed).
    let mut b = RunBuilder::new(INC, &inst());
    let s1 = b.sub(wid(1), op);
    let req = enc_request(INC, inst(), 0, 0, &[s1]);
    drive(&mut judge, &mut server, &req);
}

// Image title (<=64 B) gives refusal reason title too long (1):
// 64 accepted, 65 refused.
#[test]
fn bound_title_64() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let subs = vec![
        b.sub(wid(1), add("a", &"t".repeat(64))),
        b.sub(wid(2), add("b", &"t".repeat(65))),
    ];
    let req = enc_request(INC, inst(), 0, 0, &subs);
    drive(&mut judge, &mut server, &req);
    assert!(server.row(b"a").is_some());
    assert!(server.row(b"b").is_none());
}

// Image body (<=256 B) with rule 6: "The append limit applies to the
// resulting body's UTF-8 byte length." 256 accepted, 257 refused (6).
#[test]
fn bound_body_256() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    let subs = vec![
        b.sub(wid(1), add("a", "t")),
        b.sub(wid(2), append("a", &"x".repeat(256))),
        b.sub(wid(3), append("a", "y")),
    ];
    let req = enc_request(INC, inst(), 0, 0, &subs);
    drive(&mut judge, &mut server, &req);
    assert_eq!(server.row(b"a").map(|r| r.1.len()), Some(256));
}

// Response: "image count (<=128)". 128 owed images fit; 129 owed is
// rule 4's too many changes.
#[test]
fn bound_images_128() {
    let (mut judge, mut server) = pair();
    for i in 0..128 {
        let op = add(&format!("k{i:03}"), "t");
        let seen = server.other(&op);
        assert!(judge.other(&op, seen).is_ok());
    }
    let req = enc_request(INC, inst(), 0, 0, &[]);
    drive(&mut judge, &mut server, &req); // 128 images: sync

    let op = add("k128", "t");
    let seen = server.other(&op);
    assert!(judge.other(&op, seen).is_ok());
    let req = enc_request(INC, inst(), 0, 0, &[]);
    drive(&mut judge, &mut server, &req); // 129 owed: too many changes
}

// Response: "outcome count (<=192)". Exactly 192 owed outcomes fit;
// the 193rd unacknowledged decision is refused too many changes. The
// submissions are appends to a missing note (refused, rule 6 reason 2)
// so no reply owes any image and the outcome envelope alone binds:
// 192 distinct accepted writes would instead owe 192 write-bit images
// (rule 8) and exceed the 128-image envelope (rule 4) first.
#[test]
fn bound_outcomes_192() {
    let (mut judge, mut server) = pair();
    let mut b = RunBuilder::new(INC, &inst());
    for batch in 0..3u64 {
        let subs: Vec<Vec<u8>> = (0..64u64)
            .map(|i| {
                let n = batch * 64 + i;
                b.sub(wid(n as u8), append("ghost", "x"))
            })
            .collect();
        let req = enc_request(INC, inst(), batch * 64, 0, &subs);
        drive(&mut judge, &mut server, &req);
    }
    let s193 = b.sub(wid(193), append("ghost", "x"));
    let req = enc_request(INC, inst(), 192, 0, &[s193]);
    drive(&mut judge, &mut server, &req); // honest server: TooManyChanges
    assert!(
        judge
            .request(&req, Seen::Refused(Refusal::WrongBase))
            .is_err()
    );
}
