use super::*;
use snapback6_core::wire::{chain_next, submission_digest};

const ID: Installation = [42; 16];
const INCARNATION: u64 = 3;

fn start() -> (Server, Request) {
    let server = Server::new(INCARNATION, ID);
    let request = Request {
        incarnation: INCARNATION,
        installation: ID,
        base: 0,
        ack: 0,
        run: vec![],
    };
    (server, request)
}

fn add(number: u64, previous: Hash) -> Submission {
    let id = format!("note-{number}");
    let mut write_id = [0; 16];
    write_id[..8].copy_from_slice(&number.to_be_bytes());
    Submission::new(
        number,
        write_id,
        previous,
        &Edit::Add {
            id,
            title: "note".into(),
        },
    )
    .unwrap()
}

fn respond(server: &mut Server, request: &Request) -> Response {
    Response::decode(&server.respond(&request.encode().unwrap()).unwrap()).unwrap()
}

#[test]
fn gap_refuses_the_whole_run_at_the_current_frontier() {
    let (mut server, mut request) = start();
    let zero = chain_start(ID, INCARNATION);
    let first = add(1, zero);
    let third = add(3, first.chain);
    for run in [vec![third.clone()], vec![first, third]] {
        request.run = run;
        let response = respond(&mut server, &request);
        assert_eq!(response.reply, Reply::Gap);
        assert_eq!((response.decided_through, response.chain), (0, zero));
        assert_eq!(server.evaluations(), 0);
        assert_eq!(server.retained(), 0);
        assert!(response.images.is_empty());
        assert!(response.outcomes.is_empty());
    }
}

#[test]
fn framed_malformed_operation_gets_a_numbered_refusal() {
    let (mut server, mut request) = start();
    let zero = chain_start(ID, INCARNATION);
    let mut first = add(1, zero);
    first.operation = vec![255];
    first.digest = submission_digest(first.write_id, &first.operation);
    first.chain = chain_next(zero, first.digest);
    let second = add(2, first.chain);
    request.run = vec![first, second.clone()];
    let response = respond(&mut server, &request);
    assert_eq!(
        (response.decided_through, response.chain),
        (2, second.chain)
    );
    assert_eq!(
        response.outcomes,
        [
            (1, Outcome::Refused(Refusal::MalformedOperation)),
            (2, Outcome::Accepted { wrote: true })
        ]
    );
    assert_eq!(server.evaluations(), 1);
    assert_eq!(response.images[0].id, "note-2");
}

#[test]
fn acknowledgement_drops_the_outcome_and_keeps_the_write_id_proof() {
    let (mut server, mut request) = start();
    let first = add(1, chain_start(ID, INCARNATION));
    request.run = vec![first.clone()];
    let response = respond(&mut server, &request);
    let mut ack = request.clone();
    ack.base = response.cut;
    ack.ack = response.decided_through;
    ack.run.clear();
    assert!(respond(&mut server, &ack).outcomes.is_empty());
    assert_eq!(server.retained(), 0);
    let proof = server.decision(first.write_id).unwrap();
    assert_eq!(
        (proof.number, proof.digest, proof.chain),
        (1, first.digest, first.chain)
    );
    assert_eq!(
        respond(&mut server, &request).outcomes,
        [(1, Outcome::Accepted { wrote: true })]
    );

    request.run[0].chain[0] ^= 1;
    let response = respond(&mut server, &request);
    assert_eq!(response.reply, Reply::ChainMismatch);
    assert_eq!(response.chain, first.chain);
    assert_eq!(server.evaluations(), 1);
}

#[test]
fn both_packet_decoders_reject_every_truncation_and_trailing_bytes() {
    let (mut server, mut request) = start();
    request.run = vec![add(1, chain_start(ID, INCARNATION))];
    let request = request.encode().unwrap();
    let response = server.respond(&request).unwrap();
    let request_valid = |bytes: &[u8]| Request::decode(bytes).is_ok();
    let response_valid = |bytes: &[u8]| Response::decode(bytes).is_ok();
    for (mut packet, valid) in [
        (request, request_valid as fn(&[u8]) -> bool),
        (response, response_valid),
    ] {
        assert!(valid(&packet));
        for end in 0..packet.len() {
            assert!(!valid(&packet[..end]), "accepted a prefix of {end} bytes");
        }
        packet.push(0);
        assert!(!valid(&packet));
    }
}
