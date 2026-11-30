use crate::{journey::Road, meter::BOTH};
use snapback6_core::{
    Draft, Handle, Note, Op, Refusal, Status,
    wire::{Edit, Outcome, Request, Response},
};
use snapback6_stub::Server;

const ID: &str = "a";

fn both(name: &str, test: impl Fn(&mut Road)) {
    for kind in BOTH {
        test(&mut Road::new(name, kind));
    }
}

fn seed_server(server: &mut Server) {
    server
        .other(Edit::Add {
            id: ID.into(),
            title: "note".into(),
        })
        .unwrap();
    server.other(append("a")).unwrap();
}

fn seed(road: &mut Road) {
    road.open();
    seed_server(&mut road.server);
    road.sync();
    road.phase("setup");
    expect(road, "a", false, None, &[]);
}

fn append(text: &str) -> Edit {
    Edit::Append {
        id: ID.into(),
        text: text.into(),
    }
}

fn request(road: &mut Road) -> Vec<u8> {
    road.client().request().unwrap()
}

fn install(road: &mut Road, packet: &[u8]) -> Response {
    let reply = road.server.respond(packet).unwrap();
    road.client().install(&reply).unwrap();
    Response::decode(&reply).unwrap()
}

fn type_text(road: &mut Road, text: &str) {
    road.client().type_draft(ID, text).unwrap();
}

fn save(road: &mut Road) -> Handle {
    road.client().save(ID).unwrap()
}

fn expect(
    road: &mut Road,
    body: &str,
    pending: bool,
    draft: Option<&str>,
    statuses: &[(Handle, Status)],
) {
    assert_eq!(
        road.client().window().unwrap(),
        [Note {
            id: ID.into(),
            title: "note".into(),
            body: body.into(),
            pending
        }]
    );
    assert_eq!(
        road.client().draft(ID).unwrap(),
        draft.map(|text| Draft {
            note: ID.into(),
            text: text.into()
        })
    );
    for &(handle, status) in statuses {
        road.status(handle, status);
    }
}

fn drain(road: &mut Road) {
    for _ in 0..=snapback6_core::wire::RUN_LIMIT {
        let packet = request(road);
        let empty = Request::decode(&packet).unwrap().run.is_empty();
        install(road, &packet);
        if empty {
            break;
        }
    }
    let confirmed: Vec<_> = road
        .server
        .rows()
        .map(|(id, row)| Note {
            id: id.into(),
            title: row.title.clone(),
            body: row.body.clone(),
            pending: false,
        })
        .collect();
    assert_eq!(
        road.client().window().unwrap(),
        confirmed,
        "drained window must equal server rows"
    );
    assert!(
        Request::decode(&request(road)).unwrap().run.is_empty(),
        "drain left pending writes"
    );
}

fn h1(road: &mut Road, torn: bool) {
    seed(road);
    road.phase("before typing");
    type_text(road, "b");
    road.committed("typing", 1, 0);
    expect(road, "a", false, Some("b"), &[]);
    road.phase("before Save");
    let handle = save(road);
    road.committed("Save", 1, 0);
    expect(road, "ab", true, None, &[(handle, Status::Pending)]);
    road.phase("before pending window");
    assert_eq!(road.client().window().unwrap()[0].body, "ab");
    road.phase("pending window");
    let packet = request(road);
    road.phase("request");
    let bytes = road.server.respond(&packet).unwrap();
    let mut reply = Response::decode(&bytes).unwrap();
    let bytes = if torn {
        // Keep the newer rows but report the frontier from before this first write.
        reply.decided_through = 0;
        reply.chain = snapback6_core::wire::chain_start(reply.installation, reply.incarnation);
        reply.outcomes.clear();
        reply.encode().unwrap()
    } else {
        bytes
    };
    road.client().install(&bytes).unwrap();
    road.committed("H1 install", 0, 1);
    expect(road, "ab", false, None, &[(handle, Status::Decided)]);
    assert_eq!(reply.decided_through, handle.number);
    assert_eq!(reply.images[0].row.as_ref().unwrap().body, "ab");
    drain(road);
}

#[test]
fn h1_rows_and_frontier_share_a_cut() {
    let torn = std::env::var_os("ROAD1_BAD_CUT").is_some();
    both("same-cut", |road| h1(road, torn));
}

#[test]
fn h2_lost_reply_replays_the_run_without_applying_it_again() {
    both("lost-relative", |road| {
        seed(road);
        type_text(road, "b");
        let handle = save(road);
        expect(road, "ab", true, None, &[(handle, Status::Pending)]);

        let first = request(road);
        let lost = road.server.respond(&first).unwrap();
        assert_eq!(
            Response::decode(&lost).unwrap().decided_through,
            handle.number
        );
        assert_eq!(road.server.evaluations(), 1);
        road.server.other(append("c")).unwrap();
        expect(road, "ab", true, None, &[(handle, Status::Pending)]);

        let retry = request(road);
        assert_eq!(retry, first);
        let reply = install(road, &retry);
        assert_eq!(
            reply.outcomes,
            [(handle.number, Outcome::Accepted { wrote: true })]
        );
        assert_eq!(road.server.evaluations(), 1);
        assert_eq!(road.server.retained(), 1);
        expect(road, "abc", false, None, &[(handle, Status::Decided)]);
        drain(road);
    });
}

fn h3(road: &mut Road) {
    seed(road);
    type_text(road, "é");
    let handle = save(road);
    expect(road, "aé", true, None, &[(handle, Status::Pending)]);
    let growth = "x".repeat(254);
    road.server.other(append(&growth)).unwrap();
    let packet = request(road);
    road.phase("before refusal");
    install(road, &packet);
    road.committed("H3 refusal install", 1, 0);
    expect(
        road,
        &format!("a{growth}"),
        false,
        None,
        &[(handle, Status::Refused(Refusal::BodyTooLong))],
    );
    assert!(!road.has_intent(handle));
    drain(road);
}

#[test]
fn h3_refusal_depends_on_the_server_base() {
    both("relative-refusal", h3);
}

fn rebase_pending(road: &mut Road) -> Handle {
    seed(road);
    let without_write = request(road);
    type_text(road, "b");
    let handle = save(road);
    expect(road, "ab", true, None, &[(handle, Status::Pending)]);
    road.server.other(append("x")).unwrap();
    road.phase("before rebase");
    let reply = install(road, &without_write);
    road.committed("H4 install", 0, 1);
    assert!(reply.decided_through < handle.number);
    assert_eq!(reply.images[0].row.as_ref().unwrap().body, "ax");
    expect(road, "axb", true, None, &[(handle, Status::Pending)]);
    handle
}

fn h4(road: &mut Road) {
    let handle = rebase_pending(road);
    drain(road);
    expect(road, "axb", false, None, &[(handle, Status::Decided)]);
}

#[test]
fn h4_replays_against_a_new_confirmed_base() {
    both("new-base", h4);
}

#[test]
fn h5_refusing_the_first_leaves_only_the_pending_suffix() {
    both("refused-prefix", |road| {
        seed(road);
        type_text(road, "bbb");
        let first = save(road);
        expect(road, "abbb", true, None, &[(first, Status::Pending)]);
        let first_only = request(road);
        type_text(road, "c");
        expect(road, "abbb", true, Some("c"), &[(first, Status::Pending)]);
        let second = save(road);
        expect(
            road,
            "abbbc",
            true,
            None,
            &[(first, Status::Pending), (second, Status::Pending)],
        );

        let growth = "x".repeat(253);
        road.server.other(append(&growth)).unwrap();
        let reply = install(road, &first_only);
        assert_eq!(reply.decided_through, first.number);
        let refined = format!("a{growth}c");
        let refused = Status::Refused(Refusal::BodyTooLong);
        expect(
            road,
            &refined,
            true,
            None,
            &[(first, refused), (second, Status::Pending)],
        );
        drain(road);
        expect(
            road,
            &refined,
            false,
            None,
            &[(first, refused), (second, Status::Decided)],
        );
    });
}

#[test]
fn h6_reopen_rebuilds_the_pending_projection() {
    both("rebase-reopen", |road| {
        let number = rebase_pending(road).number;
        road.reopen();
        let handle = road.client().handle(number).unwrap();
        expect(road, "axb", true, None, &[(handle, Status::Pending)]);
        drain(road);
        expect(road, "axb", false, None, &[(handle, Status::Decided)]);
    });
}

#[test]
fn h7_save_reopens_at_either_side_of_one_commit() {
    both("save-reopen", |road| {
        seed(road);
        type_text(road, "b");
        let mut before = road.copy_store("before-save");
        seed_server(&mut before.server);
        let candidate = before.client().handle(1).unwrap();
        expect(
            &mut before,
            "a",
            false,
            Some("b"),
            &[(candidate, Status::NotSaved)],
        );
        drain(&mut before);

        road.fault.set(Some(0));
        assert!(road.client().save(ID).is_err());
        road.reopen();
        expect(
            road,
            "a",
            false,
            Some("b"),
            &[(candidate, Status::NotSaved)],
        );
        road.phase("before Save");
        let handle = save(road);
        road.committed("Save", 1, 0);
        road.reopen();
        expect(road, "ab", true, None, &[(handle, Status::Pending)]);
        drain(road);
        expect(road, "ab", false, None, &[(handle, Status::Decided)]);
    });
}

#[test]
fn copied_save_recovers_a_collected_refusal() {
    both("collected-refusal", |road| {
        seed(road);
        type_text(road, "bc");
        let handle = save(road);
        let mut copy = road.copy_store("pending-save");
        expect(&mut copy, "abc", true, None, &[(handle, Status::Pending)]);
        let packet = request(road);
        let saved = Request::decode(&packet).unwrap().run.pop().unwrap();
        let growth = "x".repeat(254);
        road.server.other(append(&growth)).unwrap();
        assert_eq!(
            install(road, &packet).outcomes,
            [(handle.number, Outcome::Refused(Refusal::BodyTooLong))]
        );
        assert_eq!(road.server.retained(), 1);
        let ack = request(road);
        assert_eq!(Request::decode(&ack).unwrap().ack, handle.number);
        install(road, &ack);
        assert_eq!(road.server.retained(), 0);
        assert_eq!(
            road.server.decision(saved.write_id).unwrap().verdict,
            Outcome::Refused(Refusal::BodyTooLong)
        );

        copy.server = std::mem::replace(&mut road.server, Server::new(0, [0; 16]));
        let retry = request(&mut copy);
        assert_eq!(retry, packet);
        install(&mut copy, &retry);
        assert_eq!(copy.server.evaluations(), 1);
        expect(
            &mut copy,
            &format!("a{growth}"),
            false,
            None,
            &[(handle, Status::Refused(Refusal::BodyTooLong))],
        );
        drain(&mut copy);
    });
}

#[test]
fn write_ids_do_not_order_projection_or_decisions() {
    both("submission-order", |road| {
        seed(road);
        let submit = |road: &mut Road, text: &str, id| {
            road.client()
                .submit_with_write_id(
                    Op::Append {
                        id: ID.into(),
                        text: text.into(),
                    },
                    [id; 16],
                )
                .unwrap()
        };
        let first = submit(road, "b", 9);
        expect(road, "ab", true, None, &[(first, Status::Pending)]);
        let first_only = request(road);
        let second = submit(road, "c", 2);
        expect(
            road,
            "abc",
            true,
            None,
            &[(first, Status::Pending), (second, Status::Pending)],
        );
        road.reopen();
        expect(
            road,
            "abc",
            true,
            None,
            &[(first, Status::Pending), (second, Status::Pending)],
        );
        let packet = request(road);
        let run = Request::decode(&packet).unwrap().run;
        assert_eq!([run[0].write_id, run[1].write_id], [[9; 16], [2; 16]]);
        install(road, &first_only);
        expect(
            road,
            "abc",
            true,
            None,
            &[(first, Status::Decided), (second, Status::Pending)],
        );
        drain(road);
        expect(
            road,
            "abc",
            false,
            None,
            &[(first, Status::Decided), (second, Status::Decided)],
        );
    });
}

#[test]
fn strict_typing_certifies_the_previous_relaxed_frontier() {
    both("strict-draft-ack", |road| {
        seed(road);
        type_text(road, "b");
        let handle = save(road);
        road.sync();
        road.reopen();
        expect(road, "ab", false, None, &[(handle, Status::Decided)]);
        let before = request(road);
        assert_eq!(Request::decode(&before).unwrap().ack, 0);
        install(road, &before);
        assert_eq!(road.server.retained(), 1);

        type_text(road, "c");
        road.reopen();
        expect(road, "ab", false, Some("c"), &[(handle, Status::Decided)]);
        let after = request(road);
        assert_eq!(Request::decode(&after).unwrap().ack, handle.number);
        install(road, &after);
        assert_eq!(
            road.server.retained(),
            0,
            "acknowledged outcomes must be collected"
        );
        drain(road);
    });
}

#[test]
fn print_relative_accounting() {
    let histories: [fn(&mut Road); 3] = [|road| h1(road, false), h4, h3];
    for history in histories {
        both("relative-accounting", |road| {
            history(road);
            road.print_relative_counts();
        });
    }
}
