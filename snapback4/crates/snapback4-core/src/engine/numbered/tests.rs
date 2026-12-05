use super::{
    Error, RefusedExchange, Server,
    packets::{
        Edit, Installation, Reply, Request, Response, Submission, chain_start, default_write_id,
    },
    program,
};
use crate::{Engine, RuntimeError, engine::program_batch::fault, store_port::AnyStore};
use notes_reference::{Edit as OtherEdit, Model, ServerError, Turn};
use std::{
    fs,
    path::{Path, PathBuf},
};

mod conformance;
mod equality;
mod legacy;
mod restore;
mod snapshot;

const INCARNATION: u64 = 7;
const ALICE: Installation = [1; 16];
const BOB: Installation = [2; 16];
const STORE_FILE: &str = "store.sqlite";
const WITNESS_FILE: &str = "notes-incarnation.json";
const STOPPED: &str = "numbered test stopped at SQLite program release";

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "snapback4-numbered-{}-{:016x}",
            std::process::id(),
            crate::ids::seed(),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct RealDoors<'a> {
    server: Option<Server>,
    path: PathBuf,
    witness: PathBuf,
    after_images: Option<Box<dyn FnOnce() + 'a>>,
}

impl RealDoors<'_> {
    fn at(directory: &Directory) -> Self {
        Self::at_peer(directory, INCARNATION, ALICE)
    }

    fn at_peer(directory: &Directory, incarnation: u64, installation: Installation) -> Self {
        let deployment = directory.path().join("deployment");
        fs::create_dir(&deployment).unwrap();
        let path = deployment.join(STORE_FILE);
        let witness = directory.path().join(WITNESS_FILE);
        let engine = create_engine(&path);
        let server = Server::create(engine, &witness, incarnation, installation).unwrap();
        Self::from_server(server, path, witness)
    }

    fn from_server(server: Server, path: PathBuf, witness: PathBuf) -> Self {
        Self {
            server: Some(server),
            path,
            witness,
            after_images: None,
        }
    }

    fn detached(&self) -> RealDoors<'static> {
        RealDoors::from_server(
            self.server.as_ref().unwrap().detached().unwrap(),
            self.path.clone(),
            self.witness.clone(),
        )
    }

    fn during<'a>(self, after_images: impl FnOnce() + 'a) -> RealDoors<'a> {
        RealDoors {
            server: self.server,
            path: self.path,
            witness: self.witness,
            after_images: Some(Box::new(after_images)),
        }
    }

    fn server(&mut self) -> &mut Server {
        self.server.as_mut().unwrap()
    }

    fn changes(&mut self) -> u64 {
        self.server()
            .engine
            .store()
            .test_with_sqlite(|store| store.test_support_conn().total_changes())
    }

    fn custody(&mut self) -> (i64, i64, i64, i64) {
        self.server().engine.store().test_with_sqlite(|store| {
            store
                .test_support_conn()
                .query_row(
                    "SELECT (SELECT cut FROM _road1_clock),
                        (SELECT count(*) FROM _road1_decisions),
                        (SELECT count(*) FROM _road1_write_ids),
                        (SELECT count(*) FROM _road1_changes)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap()
        })
    }
}

fn create_engine(path: &Path) -> Engine {
    let bound = snapback4_lang::compile(&[("schema.q".into(), program::SOURCE.into())]);
    assert!(bound.diagnostics.is_empty(), "{:#?}", bound.diagnostics);
    Engine::new_at(
        AnyStore::open(path).unwrap(),
        serde_json::from_value(serde_json::to_value(bound.schema).unwrap()).unwrap(),
        bound.programs.into_iter().map(|item| {
            serde_json::from_value(serde_json::to_value(item.program).unwrap()).unwrap()
        }),
        program::NOW,
    )
    .unwrap()
}

fn door_result<T>(value: Result<T, Error>) -> Result<T, ServerError> {
    match value {
        Ok(value) => Ok(value),
        Err(Error::Protocol(error)) => Err(match error {
            RefusedExchange::InvalidPacket => ServerError::InvalidPacket,
            RefusedExchange::WrongPeer => ServerError::WrongPeer,
            RefusedExchange::WrongBase => ServerError::WrongBase,
            RefusedExchange::TooManyChanges => ServerError::TooManyChanges,
            RefusedExchange::Exhausted => ServerError::Exhausted,
            RefusedExchange::OtherWriterRefused(reason) => {
                ServerError::OtherWriterRefused(reason as u8)
            }
        }),
        Err(Error::Engine(RuntimeError::Store(message))) if message == STOPPED => {
            Err(ServerError::Interrupted)
        }
        Err(Error::Interrupted) => Err(ServerError::Interrupted),
        Err(Error::Engine(error)) => panic!("numbered door engine error: {error}"),
    }
}

impl RealDoors<'_> {
    fn respond(&mut self, request: &[u8]) -> Result<Vec<u8>, ServerError> {
        let hook = self.after_images.take();
        door_result(self.server().respond_v1(request, || {
            if let Some(hook) = hook {
                hook();
            }
        }))
    }

    fn other(&mut self, edit: &OtherEdit) -> Result<(), ServerError> {
        let edit = match edit {
            OtherEdit::Add(id, title) => Edit::Add {
                id: id.clone(),
                title: title.clone(),
            },
            OtherEdit::Replace(id, title) => Edit::Replace {
                id: id.clone(),
                title: title.clone(),
            },
            OtherEdit::Remove(id) => Edit::Remove { id: id.clone() },
            OtherEdit::Append(id, text) => Edit::Append {
                id: id.clone(),
                text: text.clone(),
            },
        };
        door_result(self.server().other(&edit))
    }

    fn restart(&mut self) {
        drop(self.server.take());
        self.server = Some(Server::open(&self.path, &self.witness).unwrap());
    }

    fn respond_at(&mut self, request: &[u8], turn: Turn) -> Result<Vec<u8>, ServerError> {
        // No acknowledgment or decision survives the physical rollback.
        assert_eq!(turn, Turn::BeforeAcknowledgement);
        fault::with_check_hook(
            |point, index| {
                if point == fault::Point::ProgramRelease && index == 1 {
                    return Err(RuntimeError::Store(STOPPED.into()));
                }
                Ok(())
            },
            || self.respond(request),
        )
    }
}

fn submission(number: u64, previous: [u8; 32], edit: Edit) -> Submission {
    Submission::new(number, default_write_id(ALICE, number), previous, &edit).unwrap()
}

fn packet(peer: Installation, base: u64, run: impl Into<Vec<Submission>>) -> Vec<u8> {
    Request {
        incarnation: INCARNATION,
        installation: peer,
        base,
        ack: 0,
        run: run.into(),
    }
    .encode()
    .unwrap()
}

fn judged(model: &mut Model, doors: &mut RealDoors<'_>, request: &[u8]) -> Vec<u8> {
    model
        .delivered_request(request, Turn::Complete, || doors.respond(request))
        .unwrap()
        .unwrap()
}

fn add(id: &str, title: &str) -> Edit {
    Edit::Add {
        id: id.into(),
        title: title.into(),
    }
}

fn replace(id: &str, title: &str) -> Edit {
    Edit::Replace {
        id: id.into(),
        title: title.into(),
    }
}

fn append(id: &str, text: &str) -> Edit {
    Edit::Append {
        id: id.into(),
        text: text.into(),
    }
}

#[test]
fn h1_numbered_send_is_atomic_once() {
    let directory = Directory::new();
    let mut doors = RealDoors::at(&directory);
    let mut model = Model::new(INCARNATION, ALICE);
    let one = submission(1, chain_start(ALICE, INCARNATION), add("n", "first"));
    let two = submission(2, one.chain, replace("n", "second"));
    let three = submission(3, two.chain, append("n", "body"));
    let run = packet(ALICE, 0, [one.clone(), two.clone(), three.clone()]);

    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    let writes = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let observed = writes.clone();
    doors.server().engine.store().test_with_sqlite(|store| {
        store
            .test_support_conn()
            .preupdate_hook(Some(
                move |_, _: &str, table: &str, _: &rusqlite::hooks::PreUpdateCase| match table {
                    "r" => {
                        observed[0].fetch_add(1, SeqCst);
                    }
                    "_road1_decisions" => {
                        observed[1].fetch_add(1, SeqCst);
                    }
                    _ => {}
                },
            ))
            .unwrap();
    });
    // The physical fault fires after interpreting and writing number 2.
    // Number 1's ledger records also exist tentatively at that point.
    assert_eq!(
        model
            .delivered_request(&run, Turn::BeforeAcknowledgement, || {
                doors.respond_at(&run, Turn::BeforeAcknowledgement)
            })
            .unwrap(),
        None,
    );
    assert!(writes[0].load(SeqCst) >= 2);
    assert_eq!(writes[1].load(SeqCst), 1);
    doors.restart();
    assert_eq!(doors.custody(), (0, 0, 0, 0));
    assert_eq!(doors.server().engine.seq().unwrap(), 0);
    let tx = doors
        .server()
        .engine
        .store_mut()
        .read_transaction()
        .unwrap();
    assert_eq!(program::image(&tx, "n").unwrap(), None);
    tx.rollback().unwrap();
    judged(&mut model, &mut doors, &packet(ALICE, 0, []));

    let answer = judged(&mut model, &mut doors, &run);
    let response = Response::decode(&answer).unwrap();
    assert_eq!((response.cut, response.decided_through), (3, 3));
    assert_eq!(response.chain, three.chain);
    assert_eq!(response.images[0].row.as_ref().unwrap().body, "body");
    assert_eq!(doors.custody(), (3, 3, 3, 1));
    assert_eq!(doors.server().engine.seq().unwrap(), 3);

    doors.restart();
    let changes = doors.changes();
    assert_eq!(judged(&mut model, &mut doors, &run), answer);

    let future = submission(5, three.chain, add("other", "gap"));
    let gap = judged(&mut model, &mut doors, &packet(ALICE, 3, [future]));
    assert_eq!(Response::decode(&gap).unwrap().reply, Reply::Gap);
    let divergent = submission(2, one.chain, replace("n", "fork"));
    let fork = judged(&mut model, &mut doors, &packet(ALICE, 3, [divergent]));
    assert_eq!(Response::decode(&fork).unwrap().reply, Reply::ChainMismatch);

    assert_eq!(doors.changes(), changes);
    assert_eq!(doors.custody(), (3, 3, 3, 1));
    assert_eq!(doors.server().engine.seq().unwrap(), 3);
}

#[test]
fn h1_numbered_notes_verdicts_and_retained_replay() {
    use super::packets::{Outcome, Refusal, chain_next, submission_digest};

    let directory = Directory::new();
    let mut doors = RealDoors::at(&directory);
    let mut model = Model::new(INCARNATION, ALICE);
    let key = format!("\0{}", "k".repeat(127));
    let title = "é~\0";
    let one = submission(1, chain_start(ALICE, INCARNATION), add(&key, title));
    let repeated = Submission::new(2, one.write_id, one.chain, &add(&key, title)).unwrap();
    let oversized = submission(3, repeated.chain, replace("missing", &"é".repeat(33)));
    let missing = submission(4, oversized.chain, replace("missing", "title"));
    let exists = submission(5, missing.chain, add(&key, "duplicate"));
    let mut malformed = submission(6, exists.chain, add(&key, title));
    malformed.operation = vec![255];
    malformed.digest = submission_digest(malformed.write_id, &malformed.operation);
    malformed.chain = chain_next(exists.chain, malformed.digest);
    let conflict =
        Submission::new(7, one.write_id, malformed.chain, &replace(&key, "conflict")).unwrap();
    let body = format!("\0~{}", "é".repeat(127));
    let body_fits = submission(8, conflict.chain, append(&key, &body));
    let body_exceeds = submission(9, body_fits.chain, append(&key, "!"));
    let run = packet(
        ALICE,
        0,
        [
            one,
            repeated.clone(),
            oversized,
            missing,
            exists,
            malformed,
            conflict,
            body_fits,
            body_exceeds.clone(),
        ],
    );
    let response = Response::decode(&judged(&mut model, &mut doors, &run)).unwrap();
    let row = response.images[0].row.as_ref().unwrap();
    assert_eq!((&row.title[..], &row.body[..]), (title, body.as_str()));
    assert_eq!(response.images[0].id, key);
    assert_eq!(response.cut, 9);
    assert_eq!(
        doors.server().engine.seq().unwrap(),
        2,
        "only add and append evaluated a write"
    );
    assert_eq!(
        response.outcomes[2..7],
        [
            (3, Outcome::Refused(Refusal::TitleTooLong)),
            (4, Outcome::Refused(Refusal::MissingNote)),
            (5, Outcome::Refused(Refusal::AlreadyExists)),
            (6, Outcome::Refused(Refusal::MalformedOperation)),
            (7, Outcome::Refused(Refusal::WriteIdConflict)),
        ],
    );
    assert_eq!(
        response.outcomes[8],
        (9, Outcome::Refused(Refusal::BodyTooLong))
    );

    let ack = Request {
        incarnation: INCARNATION,
        installation: ALICE,
        base: 9,
        ack: 9,
        run: Vec::new(),
    }
    .encode()
    .unwrap();
    let response = Response::decode(&judged(&mut model, &mut doors, &ack)).unwrap();
    assert!(response.outcomes.is_empty());
    doors.restart();
    let replay = packet(ALICE, 9, [repeated]);
    let response = Response::decode(&judged(&mut model, &mut doors, &replay)).unwrap();
    assert_eq!(
        response.outcomes,
        vec![(2, Outcome::Accepted { wrote: true })]
    );
    assert_eq!(
        response.images[0].id, key,
        "dedup replay owes the current key image"
    );

    let remove = Edit::Remove { id: key };
    let ten = submission(10, body_exceeds.chain, remove.clone());
    let eleven = submission(11, ten.chain, remove);
    let response = Response::decode(&judged(
        &mut model,
        &mut doors,
        &packet(ALICE, 9, [ten, eleven]),
    ))
    .unwrap();
    assert!(response.images[0].row.is_none());
    assert_eq!(
        response.outcomes,
        vec![
            (10, Outcome::Accepted { wrote: true }),
            (11, Outcome::Accepted { wrote: false })
        ],
    );
}
