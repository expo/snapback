use super::super::custody::{Custody, RestoreReceipt};
use super::*;
use std::process::Command;

pub(super) fn stopped_copy(deployment: &Path, copy: &Path) {
    assert!(deployment.is_dir());
    assert!(!copy.exists());
    assert!(
        Command::new("cp")
            .arg("-a")
            .arg(deployment)
            .arg(copy)
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn h3_numbered_restore_fences_old_incarnation() {
    use super::super::packets::Outcome;

    let directory = Directory::new();
    let mut doors = RealDoors::at(&directory);
    let live = doors.path.parent().unwrap().to_owned();
    let witness = doors.witness.clone();
    let backup = directory.path().join("stopped-backup");
    let restored = directory.path().join("restored");
    let mut old_model = Model::new(INCARNATION, ALICE);
    let one = submission(1, chain_start(ALICE, INCARNATION), add("n", "one"));
    let first = judged(&mut old_model, &mut doors, &packet(ALICE, 0, [one.clone()]));
    let first = Response::decode(&first).unwrap();
    assert_eq!(first.outcomes, [(1, Outcome::Accepted { wrote: true })]);

    // Follow the documented stopped deployment copy, including sidecars.
    drop(doors.server.take());
    stopped_copy(&live, &backup);
    assert!(!backup.join(WITNESS_FILE).exists());
    doors.restart();

    let two = submission(2, one.chain, replace("n", "two"));
    let exposed = packet(ALICE, first.cut, [two.clone()]);
    let second = judged(&mut old_model, &mut doors, &exposed);
    let second = Response::decode(&second).unwrap();
    assert_eq!(
        second.outcomes,
        [
            (1, Outcome::Accepted { wrote: true }),
            (2, Outcome::Accepted { wrote: true })
        ]
    );
    assert_eq!(second.chain, two.chain);
    assert_eq!(second.images[0].row.as_ref().unwrap().title, "two");
    drop(doors);

    stopped_copy(&backup, &restored);
    let database = restored.join(STORE_FILE);
    let error = Server::open(&database, &witness).err().unwrap();
    assert!(
        error.to_string().contains("cut 1 after exposure through 2"),
        "{error}"
    );
    assert!(Server::open(&database, &restored.join(WITNESS_FILE)).is_err());

    let restore = Custody::restore_stopped(&database, &witness).unwrap();
    assert_eq!(
        restore,
        RestoreReceipt {
            incarnation: INCARNATION + 1,
            lost_cuts: Some((2, 2))
        }
    );
    let server = Server::open(&database, &witness).unwrap();
    assert_eq!(server.incarnation, restore.incarnation);
    let mut doors = RealDoors::from_server(server, database, witness);
    let writes = doors.changes();

    let mut new_model = Model::new(restore.incarnation, BOB);
    // The oracle must know this installation so that the refusal tests
    // incarnation mismatch, independently of its registration check.
    new_model.register_installation(ALICE);
    assert_eq!(
        new_model
            .delivered_request(&exposed, Turn::Complete, || doors.respond(&exposed))
            .unwrap(),
        None,
    );
    assert_eq!(doors.changes(), writes);
    assert_eq!(doors.custody(), (1, 1, 1, 1));

    // A hypothetical incarnation announcement in a v1 packet still fails
    // the frozen judge. No reply tag expresses this transition.
    let hypothetical = Response {
        incarnation: restore.incarnation,
        installation: ALICE,
        base: first.cut,
        cut: first.cut,
        decided_through: 1,
        chain: first.chain,
        reply: Reply::Sync,
        images: vec![],
        outcomes: vec![],
    }
    .encode()
    .unwrap();
    let rejected = new_model.delivered_request(&exposed, Turn::Complete, || Ok(hypothetical));
    assert!(
        rejected
            .unwrap_err()
            .contains("expected server refusal WrongPeer")
    );

    // The reference has no restore operation. Its new session is seeded
    // with the row that the judged first response proved was in the backup.
    new_model
        .other(&OtherEdit::Add("n".into(), "one".into()), || Ok(()))
        .unwrap();
    doors.server().register(BOB).unwrap();
    let poll = Request {
        incarnation: restore.incarnation,
        installation: BOB,
        base: 0,
        ack: 0,
        run: Vec::new(),
    }
    .encode()
    .unwrap();
    let reply = Response::decode(&judged(&mut new_model, &mut doors, &poll)).unwrap();
    assert_eq!(
        (reply.incarnation, reply.cut, reply.decided_through),
        (restore.incarnation, 1, 0)
    );
    assert_eq!(reply.images[0].row.as_ref().unwrap().title, "one");
}
