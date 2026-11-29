use super::{Cut, Server};
use exact_store_sqlite::SqliteDirectory;
use snapback6_poll::{Client, Edit, Refusal, Request, Verdict, Write};
use std::{fs, path::PathBuf};

const INSTALLATION: [u8; 16] = [1; 16];

fn append(text: &str) -> Edit {
    Edit::Append {
        id: "a".into(),
        text: text.into(),
    }
}

fn seed(server: &mut Server) {
    server
        .other(Edit::Add {
            id: "a".into(),
            title: "note".into(),
        })
        .unwrap();
    server.other(append("a")).unwrap();
}

#[test]
fn retry_reuses_the_verdict_and_conflict_keeps_the_first_digest() {
    let mut server = Server::new();
    seed(&mut server);
    let mut request = Request {
        installation: INSTALLATION,
        stamp: 0,
        writes: vec![Write {
            id: [9; 16],
            edit: append("b"),
        }],
    };
    let initial = server.respond(&request).unwrap();
    assert_eq!(initial.verdicts[&[9; 16]], Verdict::Accepted);
    assert_eq!(server.respond(&request).unwrap(), initial);
    request.writes[0].edit = append("c");
    let conflict = server.respond(&request).unwrap();
    assert_eq!(
        conflict.verdicts[&[9; 16]],
        Verdict::Refused(Refusal::WriteIdConflict)
    );
    assert_eq!(conflict.stamp, initial.stamp);
    assert_eq!(conflict.rows["a"].body, "ab");
    request.writes[0].edit = append("b");
    assert_eq!(server.respond(&request).unwrap(), initial);
    assert_eq!(server.decision_count(), 1);
}

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn save_and_install(cut: Cut, label: &str) -> (String, bool) {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/pollstub");
    fs::create_dir_all(&base).unwrap();
    let path = base.join(format!("{}-{label}", std::process::id()));
    fs::create_dir(&path).unwrap();
    let directory = Directory(path);
    let store = SqliteDirectory::open_exclusive(&directory.0.join("store"), 1).unwrap();
    let mut client = Client::open(store, INSTALLATION, 1).unwrap();
    let mut server = Server::with_cut(cut);
    seed(&mut server);
    let initial = client.request().unwrap().unwrap();
    client
        .install(&initial, server.respond(initial.request()).unwrap())
        .unwrap();
    client.type_draft("a", "b").unwrap();
    client.save("a").unwrap();
    let request = client.request().unwrap().unwrap();
    client
        .install(&request, server.respond(request.request()).unwrap())
        .unwrap();
    assert_eq!(server.rows()["a"].body, "ab");
    let row = client.window().unwrap().pop().unwrap();
    (row.body, row.pending)
}

#[test]
fn rows_and_verdicts_share_one_cut() {
    assert_eq!(save_and_install(Cut::Whole, "whole"), ("ab".into(), false));
}

#[test]
#[ignore = "intentional mixed-cut failure"]
fn fault_mixed_cut() {
    let old_rows = save_and_install(Cut::RowsBeforeDecision, "old-rows");
    let old_verdicts = save_and_install(Cut::VerdictsBeforeDecision, "old-verdicts");
    assert_eq!(
        [old_rows, old_verdicts],
        [("ab".into(), false), ("ab".into(), false)],
        "rows before decisions, then verdicts before decisions"
    );
}

#[test]
fn divergent_copies_are_indistinguishable_from_two_valid_requests() {
    let mut server = Server::new();
    seed(&mut server);
    let request_at_backup = Request {
        installation: INSTALLATION,
        stamp: server.stamp,
        writes: vec![],
    };
    for (id, text) in [(1, "b"), (2, "c")] {
        let mut request = request_at_backup.clone();
        request.writes.push(Write {
            id: [id; 16],
            edit: append(text),
        });
        assert_eq!(
            server.respond(&request).unwrap().verdicts[&[id; 16]],
            Verdict::Accepted
        );
    }
    assert_eq!(server.rows()["a"].body, "abc");
}

#[test]
fn forgetting_a_write_id_allows_an_old_retry_to_run_again() {
    let mut server = Server::new();
    seed(&mut server);
    let id = [1; 16];
    let request = Request {
        installation: INSTALLATION,
        stamp: server.stamp,
        writes: vec![Write {
            id,
            edit: append("b"),
        }],
    };
    assert_eq!(server.respond(&request).unwrap().rows["a"].body, "ab");
    assert_eq!(server.respond(&request).unwrap().rows["a"].body, "ab");
    server.decisions.remove(&id).unwrap();
    assert_eq!(server.respond(&request).unwrap().rows["a"].body, "abb");
}
