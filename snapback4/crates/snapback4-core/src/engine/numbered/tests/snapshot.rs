use super::*;

#[test]
fn h2_numbered_header_and_images_hold_one_snapshot() {
    let directory = Directory::new();
    let mut writer = RealDoors::at(&directory);
    writer.server().register(BOB).unwrap();
    let mut model = Model::new(INCARNATION, ALICE);
    model.register_installation(BOB);

    let one = submission(1, chain_start(ALICE, INCARNATION), add("n", "before"));
    judged(&mut model, &mut writer, &packet(ALICE, 0, [one.clone()]));

    let mut wrote_other = None;
    let edit = OtherEdit::Replace("n".into(), "other".into());
    let detached = writer.detached();
    let mut reader = detached.during(|| wrote_other = Some(writer.other(&edit)));
    let before = judged(&mut model, &mut reader, &packet(ALICE, 0, []));
    drop(reader);
    // The reader's logical turn precedes the already completed physical
    // write. Advance the judge only after judging that pinned snapshot.
    model.other(&edit, || wrote_other.unwrap()).unwrap();
    let before = Response::decode(&before).unwrap();
    assert_eq!(
        (before.cut, before.decided_through, before.chain),
        (1, 1, one.chain)
    );
    assert_eq!(before.images[0].row.as_ref().unwrap().title, "before");

    let after = judged(&mut model, &mut writer, &packet(ALICE, before.cut, []));
    let after = Response::decode(&after).unwrap();
    assert_eq!(
        (after.cut, after.decided_through, after.chain),
        (2, 1, one.chain)
    );
    assert_eq!(after.images[0].row.as_ref().unwrap().title, "other");

    let genesis = chain_start(BOB, INCARNATION);
    let bob_one = Submission::new(1, [42; 16], genesis, &append("n", "bob")).unwrap();
    let send = packet(BOB, 0, [bob_one.clone()]);
    let mut sent = None;
    let detached = writer.detached();
    let mut reader = detached.during(|| sent = Some(writer.respond(&send)));
    let before = judged(&mut model, &mut reader, &packet(BOB, 0, []));
    drop(reader);
    let written = model
        .delivered_request(&send, Turn::Complete, || sent.unwrap())
        .unwrap()
        .unwrap();
    let before = Response::decode(&before).unwrap();
    assert_eq!(
        (before.cut, before.decided_through, before.chain),
        (2, 0, genesis)
    );
    assert_eq!(before.images[0].row.as_ref().unwrap().body, "");
    assert!(before.outcomes.is_empty());

    let after = judged(&mut model, &mut writer, &packet(BOB, 0, []));
    assert_eq!(after, written);
    let after = Response::decode(&after).unwrap();
    assert_eq!(
        (after.cut, after.decided_through, after.chain),
        (3, 1, bob_one.chain)
    );
    assert_eq!(after.images[0].row.as_ref().unwrap().body, "bob");
}
