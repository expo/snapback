use crate::{journey::Road, meter::BOTH};
use snapback6_core::{Error, Op, Refusal, Status, wire::Request};

#[test]
fn refused_commit_cannot_leave_a_prediction_without_its_intent() {
    for kind in BOTH {
        let mut road = Road::new("atomic-submit", kind);
        road.seed();
        road.fault.set(Some(0));
        let op = Op::Add {
            title: "new".into(),
        };
        assert!(road.client().submit(op.clone()).is_err());
        assert!(matches!(road.client().request(), Err(Error::LostAuthority)));
        road.reopen();
        road.assert_window(&[("a", "first", false), ("z", "last", false)]);
        let request = road.client().request().unwrap();
        assert!(Request::decode(&request).unwrap().run.is_empty());
        assert_eq!(road.client().submit(op).unwrap().number, 1);
    }
}

#[test]
fn refusal_notice_and_retirement_follow_the_same_commit() {
    for kind in BOTH {
        let mut road = Road::new("atomic-install", kind);
        road.seed();
        let long = "x".repeat(65);
        let handle = road.add(&long);
        let request = road.client().request().unwrap();
        let response = road.server.respond(&request).unwrap();
        road.fault.set(Some(0));
        assert!(road.client().install(&response).is_err());
        assert!(matches!(
            road.client().poll(handle),
            Err(Error::LostAuthority)
        ));
        road.reopen();
        road.assert_window(&[
            ("a", "first", false),
            (&handle.note_id(), &long, true),
            ("z", "last", false),
        ]);
        road.status(handle, Status::Pending);
        assert!(road.has_intent(handle));
        road.client().install(&response).unwrap();
        road.reopen();
        road.assert_window(&[("a", "first", false), ("z", "last", false)]);
        road.status(handle, Status::Refused(Refusal::TitleTooLong));
        assert!(!road.has_intent(handle));
    }
}

#[test]
fn reinstalling_confirmed_values_replays_only_the_still_pending_suffix() {
    use snapback6_core::wire::Edit;

    for kind in BOTH {
        let mut road = Road::new("replace-suffix", kind);
        road.seed();
        let replace = |title: &str| Op::Replace {
            id: "a".into(),
            title: title.into(),
        };
        let first = road.client().submit(replace("mine")).unwrap();
        road.assert_window(&[("a", "mine", true), ("z", "last", false)]);
        let request = road.client().request().unwrap();
        let response = road.server.respond(&request).unwrap();
        let long = "é".repeat(33);
        let second = road.client().submit(replace(&long)).unwrap();
        road.server
            .other(Edit::Replace {
                id: "a".into(),
                title: "theirs".into(),
            })
            .unwrap();

        road.client().install(&response).unwrap();
        road.status(first, Status::Decided);
        road.status(second, Status::Pending);
        road.assert_window(&[("a", &long, true), ("z", "last", false)]);
        road.sync();
        road.status(second, Status::Refused(Refusal::TitleTooLong));
        road.assert_window(&[("a", "theirs", false), ("z", "last", false)]);

        // The older wire response cannot replace the newer confirmed title.
        road.client().install(&response).unwrap();
        road.assert_window(&[("a", "theirs", false), ("z", "last", false)]);
    }
}

#[test]
fn acknowledgement_waits_for_a_strict_commit_even_after_reopen() {
    use snapback6_core::wire::Response;

    for kind in BOTH {
        let mut road = Road::new("strict-ack", kind);
        road.seed();
        let first = road.add("one");
        road.sync();
        road.status(first, Status::Decided);
        road.reopen();
        let bytes = road.client().request().unwrap();
        assert_eq!(Request::decode(&bytes).unwrap().ack, 0);
        road.server.respond(&bytes).unwrap();
        assert_eq!(road.server.retained(), 1);

        let second = road.add("two");
        road.reopen();
        let request = road.client().request().unwrap();
        let decoded = Request::decode(&request).unwrap();
        assert_eq!(decoded.ack, first.number);
        assert_eq!(decoded.run[0].number, second.number);
        let response = road.server.respond(&request).unwrap();
        let decoded = Response::decode(&response).unwrap();
        assert_eq!(
            decoded.outcomes.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            [second.number]
        );
        assert_eq!(road.server.retained(), 1);
        road.client().install(&response).unwrap();
        road.assert_window(&[
            ("a", "first", false),
            (&first.note_id(), "one", false),
            (&second.note_id(), "two", false),
            ("z", "last", false),
        ]);
    }
}

#[test]
fn split_save_leaves_the_draft_after_submitting_the_append() {
    use snapback6_core::wire::Edit;

    for kind in BOTH {
        let mut road = Road::new("split-save", kind);
        road.seed();
        road.server
            .other(Edit::Append {
                id: "a".into(),
                text: "a".into(),
            })
            .unwrap();
        road.sync();
        road.client().type_draft("a", "b").unwrap();

        road.fault.set(Some(1));
        assert!(road.client().save("a").is_err());
        road.reopen();
        let client = road.client();
        let first = client.handle(1);
        assert_eq!(client.poll(first).unwrap(), Status::Pending);
        assert_eq!(client.draft("a").unwrap().unwrap().text, "b");
        assert_eq!(client.window().unwrap()[0].body, "ab");

        let second = client.save("a").unwrap();
        assert_eq!(client.window().unwrap()[0].body, "abb");
        road.sync();
        assert_eq!(road.client().window().unwrap()[0].body, "abb");
        road.status(first, Status::Decided);
        road.status(second, Status::Decided);
        eprintln!(
            "{kind:?}: reopened with body ab and draft b, second Save made confirmed body abb"
        );
    }
}
