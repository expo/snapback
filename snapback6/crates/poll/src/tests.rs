mod accounting;
#[cfg(unix)]
mod kill;
mod store;

use crate::{
    Client, Edit, Error, Flight, Handle, Note, Op, REQUEST_LIMIT, Refusal, Response, Status,
    Verdict, client::Fault,
};
use snapback6_pollstub::Server;
use std::collections::VecDeque;
use store::{BOTH, Kind, Location, Meter, Tally};

const INSTALLATION: [u8; 16] = [45; 16];

struct Journey {
    client: Option<Client<Meter>>,
    server: Server,
    kind: Kind,
    location: Location,
    tally: Tally,
    grant: u64,
    replies: VecDeque<(Flight, Response)>,
}

impl Journey {
    fn new(name: &str, kind: Kind, fault: Fault) -> Self {
        let location = Location::new(name, kind);
        let tally = Tally::default();
        let meter = Meter::open(&location.store(), kind, tally.clone());
        Self {
            client: Some(Client::open_with_fault(meter, INSTALLATION, 1, fault).unwrap()),
            server: Server::new(),
            kind,
            location,
            tally,
            grant: 1,
            replies: VecDeque::new(),
        }
    }

    fn client(&mut self) -> &mut Client<Meter> {
        self.client.as_mut().unwrap()
    }

    fn reopen(&mut self) {
        self.reopen_with_fault(Fault::None);
    }

    fn reopen_with_fault(&mut self, fault: Fault) {
        drop(self.client.take());
        self.grant += 1;
        let meter = Meter::open(&self.location.store(), self.kind, self.tally.clone());
        self.client = Some(Client::open_with_fault(meter, [99; 16], self.grant, fault).unwrap());
    }

    fn seed(&mut self) {
        self.server.other(add("a", "note")).unwrap();
        self.server.other(append("a")).unwrap();
        self.sync();
    }

    fn request(&mut self) -> Flight {
        self.client().request().unwrap().expect("packet ready")
    }

    fn respond(&mut self, flight: Flight) {
        // Unit tests link a second instance of the library through the server crate.
        let request = flight.request();
        let packet = snapback6_pollstub::Request {
            installation: request.installation,
            stamp: request.stamp,
            writes: request
                .writes
                .iter()
                .map(|write| snapback6_pollstub::Write {
                    id: write.id,
                    edit: write.edit.clone(),
                })
                .collect(),
        };
        let response = self.server.respond(&packet).unwrap();
        self.replies.push_back((
            flight,
            Response {
                stamp: response.stamp,
                rows: response.rows,
                verdicts: response
                    .verdicts
                    .into_iter()
                    .map(|(id, verdict)| {
                        (
                            id,
                            match verdict {
                                snapback6_pollstub::Verdict::Accepted => Verdict::Accepted,
                                snapback6_pollstub::Verdict::Refused(reason) => {
                                    Verdict::Refused(reason)
                                }
                            },
                        )
                    })
                    .collect(),
            },
        ));
    }

    fn deliver(&mut self, index: usize) -> Result<(), Error> {
        let (flight, response) = self.replies.remove(index).unwrap();
        self.client().install(&flight, response)
    }

    fn sync(&mut self) {
        let flight = self.request();
        self.respond(flight);
        self.deliver(0).unwrap();
    }

    fn save(&mut self, text: &str) -> Handle {
        self.client().type_draft("a", text).unwrap();
        self.client().save("a").unwrap()
    }

    fn body(&mut self, body: &str, pending: bool) {
        assert_eq!(
            self.client().window().unwrap(),
            [Note {
                id: "a".into(),
                title: "note".into(),
                body: body.into(),
                pending,
            }]
        );
    }

    fn status(&mut self, handle: Handle, status: Status) {
        assert_eq!(self.client().status(handle).unwrap(), status);
    }

    fn drain(&mut self) {
        while !self.replies.is_empty() {
            assert!(matches!(
                self.deliver(0),
                Ok(()) | Err(Error::StaleSnapshot | Error::IncompleteEvidence | Error::WrongFlight)
            ));
        }
        if let Some(flight) = self.client().request().unwrap() {
            self.respond(flight);
            self.deliver(0).unwrap();
        }
        let server: Vec<_> = self
            .server
            .rows()
            .iter()
            .map(|(id, row)| Note {
                id: id.clone(),
                title: row.title.clone(),
                body: row.body.clone(),
                pending: false,
            })
            .collect();
        assert_eq!(
            self.client().window().unwrap(),
            server,
            "drained window must equal server rows"
        );
        assert!(
            self.replies.is_empty() && self.client().pending_is_empty(),
            "drain left outstanding work"
        );
    }
}

fn both(name: &str, test: impl Fn(&mut Journey)) {
    for kind in BOTH {
        let mut journey = Journey::new(name, kind, Fault::None);
        test(&mut journey);
        journey.drain();
    }
}

fn add(id: &str, title: &str) -> Edit {
    Edit::Add {
        id: id.into(),
        title: title.into(),
    }
}

fn append(text: &str) -> Edit {
    Edit::Append {
        id: "a".into(),
        text: text.into(),
    }
}

#[test]
fn note_operations() {
    both("notes", |j| {
        j.server.other(add("a", "note")).unwrap();
        j.server.other(add("z", "last")).unwrap();
        j.sync();
        let titles = |j: &mut Journey| {
            j.client()
                .window()
                .unwrap()
                .into_iter()
                .map(|row| (row.title, row.pending))
                .collect::<Vec<_>>()
        };
        assert_eq!(titles(j), [("note".into(), false), ("last".into(), false)]);

        let added = j
            .client()
            .submit(Op::Add {
                title: "mine".into(),
            })
            .unwrap();
        assert!(titles(j).contains(&("mine".into(), true)));
        j.sync();
        j.status(added, Status::Accepted);
        let replaced = j
            .client()
            .submit(Op::Replace {
                id: added.note_id(),
                title: "edited".into(),
            })
            .unwrap();
        j.sync();
        j.status(replaced, Status::Accepted);
        assert!(titles(j).contains(&("edited".into(), false)));
        let removed = j
            .client()
            .submit(Op::Remove {
                id: added.note_id(),
            })
            .unwrap();
        j.sync();
        j.status(removed, Status::Accepted);

        let long = j
            .client()
            .submit(Op::Add {
                title: "x".repeat(65),
            })
            .unwrap();
        j.sync();
        j.status(long, Status::Refused(Refusal::TitleTooLong));
        assert_eq!(titles(j), [("note".into(), false), ("last".into(), false)]);
        j.reopen();
        j.status(long, Status::Refused(Refusal::TitleTooLong));
        for id in ["a", "z"] {
            j.server.other(Edit::Remove { id: id.into() }).unwrap();
        }
        j.sync();
        assert!(titles(j).is_empty());
    });
}

#[test]
fn save_and_install() {
    both("save", |j| {
        j.seed();
        let write = j.save("b");
        j.body("ab", true);
        assert_eq!(j.client().draft("a").unwrap(), None);
        j.status(write, Status::Saved);
        j.sync();
        j.body("ab", false);
        j.status(write, Status::Accepted);
    });
}

#[test]
fn lost_reply() {
    both("lost-reply", |j| {
        j.seed();
        let write = j.save("b");
        let first = j.request();
        j.respond(first.clone());
        drop(j.replies.pop_front().unwrap());
        j.server.other(append("c")).unwrap();
        let retry = j.request();
        assert_eq!(first.request(), retry.request());
        j.respond(retry);
        j.deliver(0).unwrap();
        assert_eq!(j.server.decision_count(), 1);
        j.body("abc", false);
        j.status(write, Status::Accepted);
    });
}

fn external_snapshot(j: &mut Journey) -> Handle {
    j.seed();
    let flight = j.request();
    let write = j.save("b");
    j.server.other(append("x")).unwrap();
    j.respond(flight);
    j.deliver(0).unwrap();
    j.body("axb", true);
    assert_eq!(j.client().draft("a").unwrap(), None);
    j.status(write, Status::Saved);
    write
}

#[test]
fn external_snapshot_with_pending_append() {
    both("external", |j| {
        external_snapshot(j);
    });
}

#[test]
fn refused_first_save_leaves_only_the_second() {
    both("refused-first", |j| {
        j.seed();
        let first = j.save("bbb");
        let flight = j.request();
        let second = j.save("c");
        j.body("abbbc", true);
        let external = "x".repeat(253);
        j.server.other(append(&external)).unwrap();
        j.respond(flight);
        j.deliver(0).unwrap();
        let body = format!("a{external}c");
        j.body(&body, true);
        j.status(first, Status::Refused(Refusal::BodyTooLong));
        j.status(second, Status::Saved);
        j.sync();
        j.body(&body, false);
        j.status(second, Status::Accepted);
    });
}

#[test]
fn reopen_with_pending_append() {
    both("reopen", |j| {
        let handle = external_snapshot(j);
        let old = j.request();
        j.respond(old);
        j.reopen();
        j.body("axb", true);
        j.status(handle, Status::Saved);
        assert!(matches!(j.deliver(0), Err(Error::WrongFlight)));
        j.sync();
        j.body("axb", false);
        j.status(handle, Status::Accepted);
    });
}

fn late_snapshot(j: &mut Journey) {
    j.seed();
    j.server.other(append("b")).unwrap();
    let old = j.request();
    j.respond(old);
    j.server.other(append("c")).unwrap();
    let new = j.request();
    j.respond(new);
    j.deliver(1).unwrap();
    j.body("abc", false);
    j.tally.take();
    let late = j.deliver(0);
    let refused_counts = j.tally.take();
    j.body("abc", false);
    assert!(matches!(late, Err(Error::StaleSnapshot)));
    assert_eq!(refused_counts.calls, [0; 5]);
}

#[test]
fn late_snapshot_is_refused() {
    both("late", late_snapshot);
}

#[test]
fn write_ids_sort_differently_from_admission_order() {
    both("order", |j| {
        j.seed();
        let op = |text: &str| Op::Append {
            id: "a".into(),
            text: text.into(),
        };
        let first = j.client().submit_with_write_id(op("b"), [9; 16]).unwrap();
        let older = j.request();
        let second = j.client().submit_with_write_id(op("c"), [2; 16]).unwrap();
        j.body("abc", true);
        let newer = j.request();
        let ids = newer
            .request()
            .writes
            .iter()
            .map(|item| item.id[0])
            .collect::<Vec<_>>();
        assert_eq!(ids, [9, 2]);
        j.respond(newer);
        j.respond(older);
        assert!(matches!(j.deliver(1), Err(Error::IncompleteEvidence)));
        j.body("abc", true);
        j.reopen();
        j.body("abc", true);
        assert!(matches!(j.deliver(0), Err(Error::WrongFlight)));
        let retry = j.request();
        let ids = retry
            .request()
            .writes
            .iter()
            .map(|item| item.id[0])
            .collect::<Vec<_>>();
        assert_eq!(ids, [9, 2]);
        j.respond(retry);
        j.deliver(0).unwrap();
        j.body("abc", false);
        j.status(first, Status::Accepted);
        j.status(second, Status::Accepted);
        assert_eq!(j.server.decision_count(), 2);
    });
}

#[test]
fn old_request_cannot_install_rows_with_an_unreported_effect() {
    both("missing-evidence", |j| {
        j.seed();
        let early = j.request();
        let write = j.save("b");
        let later = j.request();
        j.respond(later);
        j.respond(early);
        assert_eq!(j.replies[1].1.rows["a"].body, "ab");
        assert!(j.replies[1].1.verdicts.is_empty());
        assert!(matches!(j.deliver(1), Err(Error::IncompleteEvidence)));
        j.body("ab", true);
        j.deliver(0).unwrap();
        j.body("ab", false);
        j.status(write, Status::Accepted);
    });
}

#[test]
fn exceeding_one_request_keeps_the_unsaved_draft() {
    both("request-limit", |j| {
        j.seed();
        for _ in 0..REQUEST_LIMIT {
            j.save("b");
        }
        j.client().type_draft("a", "c").unwrap();
        assert!(matches!(j.client().save("a"), Err(Error::RequestLimit)));
        assert_eq!(j.client().draft("a").unwrap().unwrap().text, "c");
        assert_eq!(j.request().request().writes.len(), REQUEST_LIMIT);
    });
}

#[test]
#[ignore = "intentional stale-response failure"]
fn fault_install_older() {
    late_snapshot(&mut Journey::new(
        "bad-stamp",
        Kind::SQLite,
        Fault::InstallOlder,
    ));
}

#[test]
#[ignore = "intentional drain failure"]
fn fault_never_send() {
    let mut j = Journey::new("never-send", Kind::SQLite, Fault::None);
    j.seed();
    j.reopen_with_fault(Fault::NeverSend);
    j.save("b");
    j.drain();
}
