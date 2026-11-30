use super::*;

#[test]
fn numbered_fixed_a_base_above_latest_served_cut() {
    let mut history = History::new();
    let [first, _] = two_adds();
    let initial = history.sync("serve first decision", &request(ALICE_PEER, 0, 0, [first]));
    assert_eq!(initial.cut, 1);
    history.restart();
    let future = request(ALICE_PEER, initial.cut + 1, 0, []);
    assert_eq!(
        history.exchange("base is one above the current and served cut", &future),
        Err(ServerError::WrongBase)
    );
    assert_eq!(history.poll(ALICE_PEER, 0, 0), initial);
}

#[test]
fn numbered_fixed_b_rejects_a_fork_at_the_second_entry() {
    let mut history = History::new();
    let [first, second] = two_adds();
    let original = request(ALICE_PEER, 0, 0, [first.clone(), second.clone()]);
    let initial = history.sync("record both proofs", &original);
    assert_eq!((initial.cut, initial.frontier), (2, 2));

    let mut wrong_chain = second.clone();
    wrong_chain.chain[0] ^= 1;
    let mut operation = second.operation.clone();
    *operation.last_mut().unwrap() = b'!';
    let fork = Entry::raw(2, second.id, operation, first.chain);
    assert_ne!(fork.digest, second.digest);
    assert_ne!(fork.chain, second.chain);
    assert!(fork.matches(first.chain));

    for (label, altered) in [
        ("bad second chain", wrong_chain),
        ("valid second fork", fork),
    ] {
        history.restart();
        let would_ack = request(ALICE_PEER, 2, 2, [first.clone(), altered]);
        let reply = history.exchange(label, &would_ack).unwrap();
        assert_eq!(
            (reply.tag, reply.base, reply.cut, reply.frontier),
            (2, 2, 2, 2)
        );
        assert_eq!(reply.chain, second.chain);
        assert!(reply.images.is_empty() && reply.outcomes.is_empty());
        assert_eq!(history.poll(ALICE_PEER, 0, 0), initial);
    }
}

#[test]
fn numbered_fixed_c_operation_envelope_at_4229_and_4230() {
    let mut history = History::new();
    let opening = history.poll(ALICE_PEER, 0, 0);
    let entry_for = |number, chain, title_len| {
        Entry::new(
            number,
            ALICE_PEER.write_id(number),
            &OtherEdit::Add("x".repeat(128), "t".repeat(title_len)),
            chain,
        )
    };
    let at_limit = entry_for(1, opening.chain, 4096);
    assert_eq!(at_limit.operation.len(), 4229);
    history.restart();
    let answer = history.sync(
        "4229-byte operation",
        &request(ALICE_PEER, 0, 0, [at_limit.clone()]),
    );
    assert_eq!((answer.cut, answer.frontier), (1, 1));
    assert_eq!(answer.outcomes, [(1, Verdict::Refused(1))]);
    assert!(answer.images.is_empty());

    let over = entry_for(2, at_limit.chain, 4097);
    assert_eq!(over.operation.len(), 4230);
    history.restart();
    assert_eq!(
        history.exchange("4230-byte operation", &request(ALICE_PEER, 1, 1, [over])),
        Err(ServerError::InvalidPacket)
    );
    assert_eq!(history.poll(ALICE_PEER, 0, 0), answer);
}

#[test]
fn numbered_fixed_d_decides_4097_byte_title_in_a_valid_envelope() {
    let mut history = History::new();
    let opening = history.poll(ALICE_PEER, 0, 0);
    let entry = Entry::new(
        1,
        ALICE_PEER.write_id(1),
        &OtherEdit::Add("n".into(), "x".repeat(4097)),
        opening.chain,
    );
    assert_eq!(entry.operation.len(), 4103);
    assert!(entry.matches(opening.chain));
    let packet = request(ALICE_PEER, 0, 0, [entry.clone()]);
    history.restart();
    let answer = history.sync("4097-byte title in a valid envelope", &packet);
    assert_eq!(
        (answer.cut, answer.frontier, answer.chain),
        (1, 1, entry.chain)
    );
    assert_eq!(answer.outcomes, [(1, Verdict::Refused(4))]);
    assert!(answer.images.is_empty());
    history.restart();
    assert_eq!(history.sync("replay malformed decision", &packet), answer);
}

#[test]
fn numbered_fixed_e_acknowledgement_above_installation_frontier() {
    let mut history = History::new();
    let [first, _] = two_adds();
    history.sync("Alice's only decision", &request(ALICE_PEER, 0, 0, [first]));
    history.other(&OtherEdit::Add("a".into(), "note".into()), Ok(()));
    let served = history.poll(ALICE_PEER, 0, 0);
    assert_eq!((served.cut, served.frontier), (2, 1));

    history.restart();
    let above = request(ALICE_PEER, 2, 2, []);
    assert_eq!(
        history.exchange("ack two at frontier one", &above),
        Err(ServerError::WrongBase)
    );
    assert_eq!(history.poll(ALICE_PEER, 0, 0), served);
    let legal = history.poll(ALICE_PEER, 2, 1);
    assert!(legal.outcomes.is_empty() && legal.images.is_empty());
    history.restart();
    assert_eq!(history.poll(ALICE_PEER, 2, 0), legal);
}

#[test]
fn numbered_fixed_f_bobs_first_request_on_both_sides_of_alices_run() {
    for before_run in [true, false] {
        let mut history = History::new();
        let bob_request = request(BOB_PEER, 0, 0, []);
        let unknown = history.exchange("Bob before registration", &bob_request);
        assert_eq!(unknown, Err(ServerError::WrongPeer));
        history.register_bob();
        if before_run {
            let before = history.poll(BOB_PEER, 0, 0);
            assert_eq!(
                (before.cut, before.frontier, before.chain),
                (0, 0, BOB_PEER.origin())
            );
            assert!(before.images.is_empty() && before.outcomes.is_empty());
            history.restart();
        }

        let [first, second] = two_adds();
        let alice = history.sync(
            "Alice's two-entry run",
            &request(ALICE_PEER, 0, 0, [first.clone(), second]),
        );
        assert_eq!((alice.cut, alice.frontier), (2, 2));
        history.restart();
        let after = history.poll(BOB_PEER, 0, 0);
        assert_eq!(
            (after.cut, after.frontier, after.chain),
            (2, 0, BOB_PEER.origin())
        );
        assert_eq!(after.images, alice.images);
        assert!(after.outcomes.is_empty());

        let reused = Entry::raw(1, first.id, first.operation, BOB_PEER.origin());
        let forked = Entry::new(
            2,
            first.id,
            &OtherEdit::Add("different".into(), "title".into()),
            reused.chain,
        );
        let retry = request(BOB_PEER, after.cut, 0, [reused, forked]);
        let global = history.sync("Bob sees global write IDs but owns his own ledger", &retry);
        assert_eq!((global.cut, global.frontier), (4, 2));
        assert_eq!(global.images, [alice.images[0].clone()]);
        assert_eq!(
            global.outcomes,
            [(1, Verdict::Wrote), (2, Verdict::Refused(5))]
        );
        history.restart();
        assert_eq!(history.sync("Bob's restart replay", &retry), global);
    }
}

#[test]
fn numbered_written_outcomes_keep_their_image_at_base_and_after_ack_replay() {
    let mut history = History::new();
    let [first, second] = two_adds();
    let initial = history.sync(
        "commit two changes",
        &request(ALICE_PEER, 0, 0, [first.clone(), second]),
    );
    history.restart();
    let at_base = history.poll(ALICE_PEER, initial.cut, 0);
    assert_eq!(at_base.images, initial.images);
    assert_eq!(at_base.outcomes, initial.outcomes);
    let acked = history.poll(ALICE_PEER, initial.cut, initial.frontier);
    assert!(acked.images.is_empty() && acked.outcomes.is_empty());
    history.restart();
    let replay = request(ALICE_PEER, initial.cut, 0, [first]);
    let answer = history.sync("replay acknowledged write at same base", &replay);
    assert_eq!(answer.images, [initial.images[0].clone()]);
    assert_eq!(answer.outcomes, [(1, Verdict::Wrote)]);
}
