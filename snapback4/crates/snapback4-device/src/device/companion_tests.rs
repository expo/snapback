use super::*;
use crate::{call::call_text, memory::{FAIL_COMMIT_AFTER, MemoryStore}};
use serde_json::{Value as Json, json};
use std::cell::Cell;

const RESERVED: &[&str] = &[
    "write-history", "server-clock-floor", "server-clock", "delivery-active",
    "syncedAt:wall:1", "media:manifest", "media:bytes:asset",
];

fn device<S: DeviceStore>(store: S) -> Device<S> {
    let b = snapback4_lang::compile(&[("schema.q".into(), r#"
mutation send(n: int):
  require n > 0 else BAD_NUMBER
  return n
"#.into())]);
    assert!(b.diagnostics.is_empty(), "{:?}", b.diagnostics);
    Device::open_store(store, Some(Backend { generation: 1, schema: b.schema,
        programs: b.programs.into_iter().map(|p| p.program).collect() })).unwrap()
}

fn both(run: impl FnOnce(Device<MemoryStore>), native: impl FnOnce(Device<snapback4_core::store::Store>)) {
    run(device(MemoryStore::new()));
    native(device(snapback4_core::store::Store::memory().unwrap()));
}

fn admit<S: DeviceStore>(d: &mut Device<S>, id: &str, op: &str, n: i64, keys: Json) -> Json {
    call_text(d, &json!({"op":"admit", "entry": {"id":id, "op":op, "seq":1, "viewer":"alice",
        "now":100, "args":{"n":n}, "predictable":true}, "companion_keys":keys}).to_string())
}

fn keeps_first_admission<S: DeviceStore>(mut d: Device<S>) {
    d.set_meta("draft", "unsent").unwrap();
    let added = admit(&mut d, "w1", "send", 1, json!([["draft", null], ["selection", "next"]]));
    assert!(added.get("ok").is_some(), "{added}");
    let tx = d.store.transaction().unwrap();
    let kept = tx.outbox_get("w1").unwrap().unwrap();
    assert_eq!(tx.meta("client:draft").unwrap(), None);
    assert_eq!(tx.meta("client:selection").unwrap().as_deref(), Some("next"));
    tx.rollback().unwrap();
    assert_eq!(serde_json::from_str::<Json>(&kept).unwrap(), added["ok"]);
    assert!(added["ok"].get("companion_keys").is_none());
    d.set_meta("draft", "new draft").unwrap();
    let repeated = admit(&mut d, "w1", "send", 1, json!([["draft", null], ["selection", null], ["extra", "later"]]));
    assert_eq!(repeated["ok"], added["ok"]);
    assert_eq!(d.meta("draft").unwrap().as_deref(), Some("new draft"));
    assert_eq!(d.meta("selection").unwrap().as_deref(), Some("next"));
    assert_eq!(d.meta("extra").unwrap(), None);
    assert_eq!(d.queued().unwrap().len(), 1);
}

#[test]
fn companion_keys_admit_and_repeat() { both(keeps_first_admission, keeps_first_admission); }

fn keeps_edits_after_refusal<S: DeviceStore>(mut d: Device<S>) {
    d.set_meta("draft", "unsent").unwrap();
    let added = admit(&mut d, "w1", "send", 1, json!([["draft", null]]));
    assert!(added.get("ok").is_some(), "{added}");
    assert_eq!(d.meta("draft").unwrap(), None);
    assert_eq!(d.queued().unwrap().len(), 1);

    let settled = call_text(&mut d, r#"{"op":"settle","id":"w1"}"#);
    assert_eq!(settled.get("ok"), Some(&Json::Null), "{settled}");
    assert!(d.queued().unwrap().is_empty());
    assert_eq!(d.meta("draft").unwrap(), None);
}

#[test]
fn companion_keys_survive_settlement_refusal() {
    both(keeps_edits_after_refusal, keeps_edits_after_refusal);
}

#[test]
fn companion_keys_memory_admission_commits_once() {
    let mut d = device(MemoryStore::new());
    d.set_meta("draft", "unsent").unwrap();
    let before = d.store.export();

    FAIL_COMMIT_AFTER.with(|fail| fail.set(Some(0)));
    let refused = admit(&mut d, "w1", "send", 1, json!([["draft", null], ["selection", "next"]]));
    FAIL_COMMIT_AFTER.with(Cell::take);
    assert_eq!(refused["denied"]["message"], "injected commit failure");
    assert_eq!(d.store.export(), before);

    // If keys are committed separately, fail that second commit after the
    // outbox has escaped the undo boundary.
    FAIL_COMMIT_AFTER.with(|fail| fail.set(Some(1)));
    let added = admit(&mut d, "w1", "send", 1, json!([["draft", null], ["selection", "next"]]));
    FAIL_COMMIT_AFTER.with(Cell::take);
    assert_eq!(d.queued().unwrap().len(), 1, "{added}");
    assert_eq!(d.meta("draft").unwrap(), None, "{added}");
    assert_eq!(d.meta("selection").unwrap().as_deref(), Some("next"), "{added}");
    assert!(added.get("ok").is_some(), "{added}");
}

fn deletes_exactly<S: DeviceStore>(mut d: Device<S>) {
    for key in ["", "draft:", "draft:child"] { d.set_meta(key, "before").unwrap(); }
    let reply = admit(&mut d, "w1", "send", 1, json!([["", null], ["draft:", null]]));
    assert!(reply.get("ok").is_some(), "{reply}");
    assert_eq!(d.meta("").unwrap(), None);
    assert_eq!(d.meta("draft:").unwrap(), None);
    assert_eq!(d.meta("draft:child").unwrap().as_deref(), Some("before"));
    assert_eq!(d.queued().unwrap().len(), 1);
}

#[test]
fn companion_keys_delete_exactly() { both(deletes_exactly, deletes_exactly); }

fn refused<S: DeviceStore>(mut d: Device<S>, scenario: &str) {
    let mut op = "send";
    let mut n = 2;
    let mut keys = json!([["draft", "after"], ["selection", "new"]]);
    d.set_meta("draft", "before").unwrap();
    let expected = match scenario {
        "missing" => { op = "missing"; "E_OP" }
        "id reuse" => {
            assert!(admit(&mut d, "w", "send", 1, json!([])).get("ok").is_some());
            "E_WRITE_ID_REUSE"
        }
        "adoption" => { d.store.set_meta(BACKEND_REQUIRED, "new-owner").unwrap(); "E_ADMISSION_STORE" }
        "restore" => { d.store.set_meta(store_identity::RESTORE_REFUSED, "1").unwrap(); "E_STORE_RESTORE" }
        "obsolete owner" => { d.store.set_meta(BACKEND_IDENTITY, "obsolete").unwrap(); "E_PREDICT" }
        "authored" => { n = 0; "BAD_NUMBER" }
        "count" => { keys = json!(vec![("draft", "after"); 17]); "E_ADMISSION_KEYS" }
        "key bytes" => { keys[1][0] = json!("é".repeat(129)); "E_ADMISSION_KEYS" }
        "value bytes" => { keys[1][1] = json!("é".repeat(32 * 1024)); "E_ADMISSION_KEYS" }
        "shape" => { keys[1] = json!(["selection"]); "E_ADMISSION_KEYS" }
        "upload" => "E_ADMISSION_KEYS",
        reserved => { keys[1][0] = json!(reserved); "E_ADMISSION_KEYS" }
    };
    let before = d.queued().unwrap();
    let reply = if scenario == "upload" {
        call_text(&mut d, &json!({"op":"admit_upload", "companion_keys": keys}).to_string())
    } else {
        admit(&mut d, "w", op, n, keys)
    };
    assert_eq!(reply["denied"]["code"], expected, "{scenario}: {reply}");
    if RESERVED.contains(&scenario) {
        assert!(reply["denied"]["message"].as_str().unwrap().contains(scenario), "{reply}");
    }
    assert_eq!(d.queued().unwrap(), before);
    assert_eq!(d.meta("draft").unwrap().as_deref(), Some("before"));
    assert_eq!(d.meta("selection").unwrap(), None);
}

#[test]
fn companion_keys_refusals_leave_no_writes() {
    for scenario in ["missing", "id reuse", "adoption", "restore", "obsolete owner", "authored", "count",
        "key bytes", "value bytes", "shape", "upload"].into_iter().chain(RESERVED.iter().copied()) {
        both(|d| refused(d, scenario), |d| refused(d, scenario));
    }
}

fn accepts_inclusive_limits<S: DeviceStore>(mut d: Device<S>) {
    let key = "é".repeat(128);
    let value = "é".repeat(32 * 1024);
    let mut keys = vec![(key.clone(), value.clone())];
    keys.extend((1..16).map(|i| (format!("key-{i}"), String::new())));
    let reply = admit(&mut d, "w", "send", 1, json!(keys));
    assert!(reply.get("ok").is_some(), "{reply}");
    assert!(d.meta(&key).unwrap().as_deref() == Some(value.as_str()), "the 64 KiB value should be stored verbatim");
    assert_eq!(d.meta("key-15").unwrap().as_deref(), Some(""));
}

#[test]
fn companion_keys_accept_limits() { both(accepts_inclusive_limits, accepts_inclusive_limits); }
