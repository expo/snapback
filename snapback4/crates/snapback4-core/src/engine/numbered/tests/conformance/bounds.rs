use super::*;

fn fill_images(history: &mut History) {
    for number in 0..128 {
        history.other(
            &OtherEdit::Add(format!("row-{number:03}"), "title".into()),
            Ok(()),
        );
    }
}

#[test]
fn numbered_image_envelope_at_128_and_129() {
    let mut history = History::new();
    history.poll(ALICE_PEER, 0, 0);
    fill_images(&mut history);
    history.restart();
    let at_limit = history.poll(ALICE_PEER, 0, 0);
    assert_eq!(
        (at_limit.cut, at_limit.images.len(), at_limit.frontier),
        (128, 128, 0)
    );

    let last = OtherEdit::Add("row-128".into(), "title".into());
    history.other(&last, Ok(()));
    history.restart();
    let old_base = request(ALICE_PEER, 0, 0, []);
    assert_eq!(
        history.exchange("129 committed changes after base zero", &old_base),
        Err(ServerError::TooManyChanges)
    );
    let next = history.poll(ALICE_PEER, at_limit.cut, 0);
    assert_eq!((next.cut, next.frontier, next.images.len()), (129, 0, 1));
    assert_eq!(next.images[0].0, last.id());
}

#[test]
fn numbered_image_overflow_rolls_back_a_fresh_write() {
    let mut history = History::new();
    fill_images(&mut history);
    let at_limit = history.poll(ALICE_PEER, 0, 0);
    assert_eq!((at_limit.cut, at_limit.images.len()), (128, 128));
    let [_, second] = two_adds();
    let entry = Entry::raw(1, second.id, second.operation, ALICE_PEER.origin());
    history.restart();
    let old_base = request(ALICE_PEER, 0, 0, [entry.clone()]);
    assert_eq!(
        history.exchange("fresh write would owe 129 images", &old_base),
        Err(ServerError::TooManyChanges)
    );
    history.restart();
    let before = history.poll(ALICE_PEER, at_limit.cut, 0);
    assert_eq!(
        (before.cut, before.frontier, before.chain),
        (128, 0, ALICE_PEER.origin())
    );
    assert!(before.images.is_empty() && before.outcomes.is_empty());
    let new_base = request(ALICE_PEER, at_limit.cut, 0, [entry]);
    let next = history.sync("fresh write at advanced base", &new_base);
    assert_eq!((next.cut, next.frontier, next.images.len()), (129, 1, 1));
    assert_eq!(next.outcomes, [(1, Verdict::Wrote)]);
}

#[test]
fn numbered_outcome_envelope_at_192_and_193() {
    let mut history = History::new();
    let opening = history.poll(ALICE_PEER, 0, 0);
    let mut chain = opening.chain;
    let remove = OtherEdit::Remove("never-existed".into());
    let mut entry_at = |number| {
        let entry = Entry::new(number, ALICE_PEER.write_id(number), &remove, chain);
        chain = entry.chain;
        entry
    };
    for completed in [0, 64, 128] {
        history.restart();
        let run = (completed + 1..=completed + 64)
            .map(&mut entry_at)
            .collect::<Vec<_>>();
        let reply = history.sync(
            "64 more unacknowledged outcomes",
            &request(ALICE_PEER, completed, 0, run),
        );
        assert_eq!(reply.cut, completed + 64);
        assert_eq!(reply.frontier, reply.cut);
        assert!(reply.images.is_empty());
        assert_eq!(
            reply.outcomes,
            (1..=completed + 64)
                .map(|number| (number, Verdict::Unchanged))
                .collect::<Vec<_>>()
        );
    }
    let next = entry_at(193);
    let would_overflow = request(ALICE_PEER, 192, 0, [next.clone()]);
    history.restart();
    assert_eq!(
        history.exchange("193rd owed outcome", &would_overflow),
        Err(ServerError::TooManyChanges)
    );
    history.restart();
    let capped = history.poll(ALICE_PEER, 192, 0);
    assert_eq!(
        (capped.cut, capped.frontier, capped.outcomes.len()),
        (192, 192, 192)
    );
    let after_ack = history.sync(
        "admit 193 after one acknowledgement",
        &request(ALICE_PEER, 192, 1, [next]),
    );
    assert_eq!(
        (after_ack.cut, after_ack.frontier, after_ack.outcomes.len()),
        (193, 193, 192)
    );
    assert_eq!(after_ack.outcomes[0], (2, Verdict::Unchanged));
    history.restart();
    let retained = history.poll(ALICE_PEER, 192, 0);
    assert_eq!(retained, after_ack);
}

#[test]
fn numbered_other_writer_id_and_title_limits() {
    for (label, id_len, title_len, expected) in [
        ("empty ID", 0, 1, Err(ServerError::InvalidPacket)),
        ("128-byte ID", 128, 1, Ok(())),
        ("129-byte ID", 129, 1, Err(ServerError::InvalidPacket)),
        (
            "4096-byte title",
            1,
            4096,
            Err(ServerError::OtherWriterRefused(1)),
        ),
        (
            "4097-byte title",
            1,
            4097,
            Err(ServerError::OtherWriterRefused(1)),
        ),
    ] {
        let mut history = History::new();
        let initial = history.poll(ALICE_PEER, 0, 0);
        history.restart();
        let id = "x".repeat(id_len);
        let title = "t".repeat(title_len);
        history.other(&OtherEdit::Add(id.clone(), title.clone()), expected);
        history.restart();
        let reply = history.poll(ALICE_PEER, 0, 0);
        if expected.is_ok() {
            assert_eq!((reply.cut, reply.frontier), (1, 0), "{label}");
            assert_eq!(
                reply.images,
                [(
                    id,
                    Some(notes_reference::Row {
                        title,
                        body: String::new()
                    })
                )]
            );
        } else {
            assert_eq!(reply, initial, "{label}");
        }
    }
}

#[test]
fn numbered_noop_other_writer_advances_to_a_valid_unserved_cut() {
    let mut history = History::new();
    let before = history.poll(ALICE_PEER, 0, 0);
    history.other(&OtherEdit::Remove("absent".into()), Ok(()));
    history.restart();
    let new_cut = history.poll(ALICE_PEER, 0, 0);
    assert_eq!(new_cut.cut, before.cut + 1);
    assert_eq!(new_cut.frontier, 0);
    assert!(new_cut.images.is_empty() && new_cut.outcomes.is_empty());

    // A cut exists at commit. The latest cut can be newer than the last served cut.
    history.other(&OtherEdit::Remove("still-absent".into()), Ok(()));
    history.restart();
    let answer = history.poll(ALICE_PEER, 2, 0);
    assert_eq!((answer.base, answer.cut, answer.frontier), (2, 2, 0));
    assert!(answer.images.is_empty() && answer.outcomes.is_empty());
}
