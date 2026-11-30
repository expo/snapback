use super::meter::{BOTH, Counts, Fault, Kind, Location, Meter, Tally};
use snapback6_core::{
    Client, Error, Handle, Op, Refusal, Status,
    wire::{Edit, Outcome, Request, Response},
};
use snapback6_stub::Server;

const INSTALLATION: [u8; 16] = [45; 16];
const INCARNATION: u64 = 7;
const SEED: &[(&str, &str, bool)] = &[("a", "first", false), ("z", "last", false)];

pub(crate) struct Road {
    pub(crate) client: Option<Client<Meter>>,
    pub(crate) store: Option<Meter>,
    pub(crate) server: Server,
    pub(crate) fault: Fault,
    counts: Tally,
    location: Location,
    kind: Kind,
    grant: u64,
    phases: Vec<(&'static str, Counts)>,
}

impl Road {
    pub(crate) fn new(name: &str, kind: Kind) -> Self {
        Self {
            location: Location::new(name, kind),
            kind,
            grant: 0,
            client: None,
            store: None,
            server: Server::new(INCARNATION, INSTALLATION),
            counts: Tally::default(),
            fault: Fault::default(),
            phases: vec![],
        }
    }

    pub(crate) fn open(&mut self) {
        assert!(self.client.is_none() && self.store.is_none());
        self.grant += 1;
        let store = Meter::open(
            &self.location,
            self.kind,
            self.counts.clone(),
            self.fault.clone(),
        );
        let id = if self.grant == 1 {
            INSTALLATION
        } else {
            [99; 16]
        };
        self.client = Some(Client::open(store.clone(), id, INCARNATION, self.grant).unwrap());
        self.store = Some(store);
    }

    pub(crate) fn client(&mut self) -> &mut Client<Meter> {
        self.client.as_mut().unwrap()
    }

    pub(crate) fn reopen(&mut self) {
        drop(self.client.take());
        drop(self.store.take());
        self.open();
        self.client().certify().unwrap();
    }

    pub(crate) fn copy_store(&mut self, name: &str) -> Self {
        drop(self.client.take());
        drop(self.store.take());
        let mut copy = Self::new(name, self.kind);
        self.location.copy_store_to(&copy.location);
        self.open();
        self.client().certify().unwrap();
        copy.open();
        copy.client().certify().unwrap();
        copy
    }

    pub(crate) fn sync(&mut self) {
        let request = self.client().request().unwrap();
        let response = self.server.respond(&request).unwrap();
        self.client().install(&response).unwrap();
    }

    pub(crate) fn seed(&mut self) {
        self.open();
        self.seed_server();
        self.sync();
        self.counts.take();
    }

    fn seed_server(&mut self) {
        for &(id, title, _) in SEED {
            self.server
                .other(Edit::Add {
                    id: id.into(),
                    title: title.into(),
                })
                .unwrap();
        }
    }

    pub(crate) fn add(&mut self, title: &str) -> Handle {
        self.client()
            .submit(Op::Add {
                title: title.into(),
            })
            .unwrap()
    }

    pub(crate) fn assert_window(&mut self, expected: &[(&str, &str, bool)]) {
        let actual = self.client().window().unwrap();
        let actual: Vec<_> = actual
            .iter()
            .map(|note| (note.id.as_str(), note.title.as_str(), note.pending))
            .collect();
        assert_eq!(actual, expected);
    }

    pub(crate) fn status(&mut self, handle: Handle, expected: Status) {
        assert_eq!(self.client().poll(handle).unwrap(), expected);
    }

    pub(crate) fn has_intent(&self, handle: Handle) -> bool {
        self.client
            .as_ref()
            .unwrap()
            .writes()
            .unwrap()
            .iter()
            .any(|write| {
                write.handle == handle && write.state == snapback6_core::WriteState::Pending
            })
    }

    pub(crate) fn phase(&mut self, name: &'static str) {
        self.phases.push((name, self.counts.take()));
    }

    pub(crate) fn print_relative_counts(&self) {
        for (phase, c) in &self.phases {
            if !matches!(
                *phase,
                "typing"
                    | "Save"
                    | "pending window"
                    | "H1 install"
                    | "H3 refusal install"
                    | "H4 install"
            ) {
                continue;
            }
            assert_eq!((c.maintenance, c.space), (0, 0));
            println!(
                "| {:?} | {phase} | {} / {} / {} / {} / {} | {} ({}) | {} | {} / {} | {} / {} |",
                self.kind,
                c.open,
                c.get,
                c.gather,
                c.range,
                c.commit,
                c.read,
                c.misses,
                c.read_bytes,
                c.staged,
                c.staged_bytes,
                c.strict,
                c.relaxed,
            );
            if std::env::var_os("ROAD1_FAMILIES").is_some() {
                eprintln!("{phase}: {:?}", c.by_family);
            }
        }
    }

    pub(crate) fn committed(&mut self, name: &'static str, strict: usize, relaxed: usize) {
        self.phase(name);
        let (_, counts) = self.phases.last().unwrap();
        assert_eq!(
            (counts.commit, counts.strict, counts.relaxed),
            (strict + relaxed, strict, relaxed)
        );
    }
}

fn first_sync(road: &mut Road) {
    road.open();
    road.assert_window(&[]);
    // The first open records the layout, then the client initializes the source.
    road.committed("open & empty view", 2, 0);
    road.seed_server();
    road.sync();
    road.committed("first sync", 0, 1);
    road.assert_window(SEED);
    road.phase("view");
}

fn submit(road: &mut Road) {
    road.seed();
    let handle = road.add("new");
    road.committed("submit", 1, 0);
    road.assert_window(&[SEED[0], (&handle.note_id(), "new", true), SEED[1]]);
    road.status(handle, Status::Pending);
    road.phase("view & poll");
}

fn confirm(road: &mut Road) {
    road.seed();
    let handle = road.add("new");
    road.counts.take();
    let request = road.client().request().unwrap();
    road.phase("request");
    let response = road.server.respond(&request).unwrap();
    road.client().install(&response).unwrap();
    road.committed("install", 0, 1);
    road.assert_window(&[SEED[0], (&handle.note_id(), "new", false), SEED[1]]);
    road.status(handle, Status::Decided);
    road.phase("view & poll");
    assert!(!road.has_intent(handle));
}

fn other_writer(road: &mut Road) {
    road.seed();
    let handle = road.add("new");
    road.sync();
    road.counts.take();
    road.server
        .other(Edit::Replace {
            id: "a".into(),
            title: "edited".into(),
        })
        .unwrap();
    road.server.other(Edit::Remove { id: "z".into() }).unwrap();
    let request = road.client().request().unwrap();
    road.phase("request");
    let response = road.server.respond(&request).unwrap();
    road.client().install(&response).unwrap();
    road.committed("install edit & remove", 0, 1);
    road.assert_window(&[("a", "edited", false), (&handle.note_id(), "new", false)]);
    road.status(handle, Status::Decided);
    road.phase("view & poll");
}

fn refuse(road: &mut Road) {
    road.seed();
    let long = "a".repeat(65);
    let handle = road.add(&long);
    road.committed("submit", 1, 0);
    road.assert_window(&[SEED[0], (&handle.note_id(), &long, true), SEED[1]]);
    road.status(handle, Status::Pending);
    road.phase("pending view & poll");
    let request = road.client().request().unwrap();
    road.phase("request");
    let response = road.server.respond(&request).unwrap();
    road.client().install(&response).unwrap();
    road.committed("install refusal", 1, 0);
    road.assert_window(SEED);
    road.status(handle, Status::Refused(Refusal::TitleTooLong));
    road.phase("refused view & poll");
    road.reopen();
    road.assert_window(SEED);
    road.status(handle, Status::Refused(Refusal::TitleTooLong));
    road.phase("reopen, view & poll");
    assert!(!road.has_intent(handle));
    let ack = Request::decode(&road.client().request().unwrap()).unwrap();
    assert_eq!(ack.ack, handle.number());
}

fn run_of_three(road: &mut Road) {
    road.seed();
    let first = road.add("one");
    let second = road.add("two");
    let third = road
        .client()
        .submit(Op::Remove {
            id: first.note_id(),
        })
        .unwrap();
    road.committed("three submits", 3, 0);
    road.assert_window(&[SEED[0], (&second.note_id(), "two", true), SEED[1]]);
    for handle in [first, second, third] {
        road.status(handle, Status::Pending);
    }
    road.phase("pending view & polls");
    let request = road.client().request().unwrap();
    let decoded = Request::decode(&request).unwrap();
    assert_eq!(
        decoded.run.iter().map(|s| s.number).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    road.phase("request");
    let response = road.server.respond(&request).unwrap();
    assert_eq!(
        Response::decode(&response).unwrap().outcomes,
        (1..=3)
            .map(|n| (n, Outcome::Accepted { wrote: true }))
            .collect::<Vec<_>>()
    );
    road.client().install(&response).unwrap();
    road.committed("install run", 0, 1);
    road.assert_window(&[SEED[0], (&second.note_id(), "two", false), SEED[1]]);
    for handle in [first, second, third] {
        road.status(handle, Status::Decided);
    }
    road.phase("confirmed view & polls");
}

fn lost_response(road: &mut Road) {
    road.seed();
    let a = road.add("one");
    let b = road.add("two");
    road.counts.take();
    let first = road.client().request().unwrap();
    let dropped = road.server.respond(&first).unwrap();
    assert_eq!(road.server.evaluations(), 2);
    road.phase("first request");
    road.assert_window(&[
        SEED[0],
        (&a.note_id(), "one", true),
        (&b.note_id(), "two", true),
        SEED[1],
    ]);
    road.status(a, Status::Pending);
    road.status(b, Status::Pending);
    road.phase("pending view & polls");
    let retry = road.client().request().unwrap();
    assert_eq!(retry, first);
    road.phase("retry request");
    let replay = road.server.respond(&retry).unwrap();
    assert_eq!(replay, dropped);
    assert_eq!(road.server.evaluations(), 2);
    assert_eq!(road.server.retained(), 2);
    road.client().install(&replay).unwrap();
    road.committed("install replay", 0, 1);
    road.assert_window(&[
        SEED[0],
        (&a.note_id(), "one", false),
        (&b.note_id(), "two", false),
        SEED[1],
    ]);
    road.status(a, Status::Decided);
    road.status(b, Status::Decided);
    road.phase("confirmed view & polls");
}

fn pending_reopen(road: &mut Road) {
    road.seed();
    let id = road.add("saved").note_id();
    road.committed("submit", 1, 0);
    road.reopen();
    road.assert_window(&[SEED[0], (&id, "saved", true), SEED[1]]);
    road.phase("drop, reopen & view");
    let request = road.client().request().unwrap();
    let request_body = Request::decode(&request).unwrap();
    let saved = &request_body.run[0];
    assert_eq!(saved.edit().unwrap().id(), id);
    let handle = road.client().writes().unwrap()[0].handle;
    road.status(handle, Status::Pending);
    road.phase("request & recovered handle");
    let response = road.server.respond(&request).unwrap();
    road.client().install(&response).unwrap();
    road.committed("install", 0, 1);
    road.assert_window(&[SEED[0], (&id, "saved", false), SEED[1]]);
    road.status(handle, Status::Decided);
    road.phase("confirmed view & poll");
    assert!(!road.has_intent(handle));
}

fn chain_mismatch(road: &mut Road) {
    road.seed();
    let handle = road.add("pending");
    road.counts.take();
    let request = road.client().request().unwrap();
    road.phase("request");
    let response = road.server.respond(&request).unwrap();
    let mut response = Response::decode(&response).unwrap();
    response.chain[0] ^= 1;
    assert!(matches!(
        road.client().install(&response.encode().unwrap()),
        Err(Error::ChainMismatch)
    ));
    road.committed("reject install", 0, 0);
    road.assert_window(&[SEED[0], (&handle.note_id(), "pending", true), SEED[1]]);
    road.status(handle, Status::Pending);
    road.phase("view & poll");
    assert!(road.has_intent(handle));
    assert_eq!(road.client().request().unwrap(), request);
}

fn both(name: &str, f: fn(&mut Road)) {
    for kind in BOTH {
        f(&mut Road::new(name, kind));
    }
}

#[test]
fn step_1_first_sync() {
    both("first_sync", first_sync);
}

#[test]
fn step_2_submit() {
    both("submit", submit);
}

#[test]
fn step_3_confirm() {
    both("confirm", confirm);
}

#[test]
fn step_4_other_writer() {
    both("other_writer", other_writer);
}

#[test]
fn step_5_refuse() {
    both("refuse", refuse);
}

#[test]
fn step_6_run_of_three() {
    both("run_of_three", run_of_three);
}

#[test]
fn step_7_lost_response() {
    both("lost_response", lost_response);
}

#[test]
fn step_8_pending_reopen() {
    both("pending_reopen", pending_reopen);
}

#[test]
fn step_9_chain_mismatch() {
    both("chain_mismatch", chain_mismatch);
}

#[test]
fn print_accounting() {
    let steps: [fn(&mut Road); 9] = [
        first_sync,
        submit,
        confirm,
        other_writer,
        refuse,
        run_of_three,
        lost_response,
        pending_reopen,
        chain_mismatch,
    ];
    println!(
        "| Step | Store | Phase | Open / get / gather / range / commit | Read keys (miss) | Read B | Staged keys / B | Strict / relaxed | Own keys reference |"
    );
    println!("| ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | --- |");
    for (i, step) in steps.into_iter().enumerate() {
        for kind in BOTH {
            let mut road = Road::new("account", kind);
            step(&mut road);
            for (phase, c) in &road.phases {
                assert_eq!((c.maintenance, c.space), (0, 0));
                let reference = match (i + 1, *phase) {
                    (2 | 5 | 8, "submit") => "send 3 / 730, 1 strict",
                    (4, "install edit & remove") => "1 read and 1 staged per edit, plus header",
                    _ => "",
                };
                println!(
                    "| {} | {kind:?} | {phase} | {} / {} / {} / {} / {} | {} ({}) | {} | {} / {} | {} / {} | {reference} |",
                    i + 1,
                    c.open,
                    c.get,
                    c.gather,
                    c.range,
                    c.commit,
                    c.read,
                    c.misses,
                    c.read_bytes,
                    c.staged,
                    c.staged_bytes,
                    c.strict,
                    c.relaxed,
                );
            }
            if std::env::var_os("ROAD1_FAMILIES").is_some() {
                for (phase, c) in &road.phases {
                    eprintln!("{} {kind:?} {phase}: {:?}", i + 1, c.by_family);
                }
            }
        }
    }
}
