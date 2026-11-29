//! Executable intermediate states of the original, split source port.

use crate::{journey::Road, meter::BOTH};
use snapback6_core::{Op, Status};

#[test]
fn cut_between_submit_commits_leaves_a_prediction_without_its_intent() {
    for kind in BOTH {
        let mut road = Road::new("split-submit", kind);
        road.seed();
        road.fault.set(Some(1));
        assert!(
            road.client()
                .submit(Op::Add {
                    title: "ghost".into()
                })
                .is_err()
        );
        road.reopen();
        road.assert_window(&[
            ("a", "first", false),
            ("note-0000000000000001", "ghost", true),
            ("z", "last", false),
        ]);
        let request = road.client().request().unwrap();
        assert!(
            snapback6_core::wire::Request::decode(&request)
                .unwrap()
                .run
                .is_empty()
        );
    }
}

#[test]
fn cut_between_install_commits_loses_the_refusal() {
    for kind in BOTH {
        let mut road = Road::new("split-install", kind);
        road.seed();
        let handle = road.add(&"x".repeat(65));
        let request = road.client().request().unwrap();
        let response = road.server.respond(&request).unwrap();
        road.fault.set(Some(1));
        assert!(road.client().install(&response).is_err());
        road.reopen();
        road.assert_window(&[("a", "first", false), ("z", "last", false)]);
        road.status(handle, Status::Decided);
        assert!(road.has_intent(handle));
    }
}
