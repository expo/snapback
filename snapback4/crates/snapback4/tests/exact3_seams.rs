//! End-to-end integration tests for `snapback4 schema` and `snapback4 sim`
//! over the real `apps/chat` Quarry project.

use serde_json::{json, Value as Json};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_snapback4"))
}

fn chat_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("apps/chat")
}

#[test]
fn schema_exports_both_snapback_and_exact_formats_statically() {
    let sb = Command::new(bin())
        .args(["schema", chat_dir().to_str().unwrap(), "--json"])
        .output()
        .expect("run snapback4 schema");
    assert!(
        sb.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sb.stderr)
    );
    let sb_json: Json = serde_json::from_slice(&sb.stdout).expect("valid json");
    assert_eq!(sb_json["snapback4"], env!("CARGO_PKG_VERSION"));
    assert!(sb_json["device_compatibility"]["capabilities"].is_array());
    assert!(sb_json["tables"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "messages"));
    assert!(sb_json["ops"]
        .as_array()
        .unwrap()
        .iter()
        .any(|o| o["name"] == "thread" && o["kind"] == "query"));

    let out_file = std::env::temp_dir().join(format!(
        "snapback4-schema-exact-test-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&out_file);
    let exact = Command::new(bin())
        .args([
            "schema",
            chat_dir().to_str().unwrap(),
            "--format",
            "exact",
            "--out",
            out_file.to_str().unwrap(),
        ])
        .output()
        .expect("run snapback4 schema --format exact");
    assert!(
        exact.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&exact.stderr)
    );
    let text = std::fs::read_to_string(&out_file).expect("written schema file");
    let _ = std::fs::remove_file(&out_file);
    let exact_json: Json = serde_json::from_str(&text).expect("valid exact schema json");
    assert_eq!(exact_json["kind"], "schema");
    assert_eq!(exact_json["name"], "chat");
    assert_eq!(
        exact_json["compatibility"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(exact_json["shapes"]["Messages"]["body"].is_string());
    assert_eq!(exact_json["shapes"]["Messages"]["pending"], "option<bool>");
    assert!(exact_json["sources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "thread"));
    assert!(exact_json["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["name"] == "send"
            && m["refusals"]
                .as_array()
                .is_some_and(|r| r.iter().any(|c| c == "NOT_MEMBER"))));
}

#[test]
fn sim_runs_frozen_clock_mutations_revocation_crash_and_snapshot_restore() {
    let mut child = Command::new(bin())
        .args([
            "sim",
            chat_dir().to_str().unwrap(),
            "--clock",
            "1700000000000",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn snapback4 sim");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut rpc = |req: Json| -> Json {
        writeln!(stdin, "{}", req).unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "sim closed stdout unexpectedly");
        serde_json::from_str(line.trim()).expect("valid reply json")
    };

    // 1. Provenance reports strictly frozen virtual clock.
    let prov = rpc(json!({ "op": "provenance" }));
    assert_eq!(prov["kind"], "provenance");
    assert_eq!(prov["provenance"]["name"], "snapback4-sim");
    assert_eq!(prov["provenance"]["frozen_clock"], true);

    // 2. Reset at fixed virtual clock and seed conversation + alice membership.
    assert_eq!(
        rpc(json!({ "op": "reset", "seed": 7, "clock_ms": 1700000001000u64 }))["kind"],
        "ok"
    );
    let seed_body = json!({
        "conversations": [{
            "id": "conv-1",
            "title": "General",
            "creatorId": "dev:alice"
        }],
        "memberships": [{
            "id": "mem-1",
            "conversationId": "conv-1",
            "principal": "dev:alice",
            "role": "admin",
            "joinedAt": 1700000001000i64
        }]
    })
    .to_string();
    let seeded = rpc(json!({
        "op": "handle-request",
        "replica": 1,
        "request": { "method": "POST", "path": "/seed", "body": seed_body }
    }));
    assert_eq!(seeded["kind"], "response");
    assert_eq!(seeded["response"]["status"], 200, "{seeded}");

    // 3. Advance clock deterministically and run real `send` mutation as alice.
    assert_eq!(
        rpc(json!({ "op": "set-clock", "clock_ms": 1700000005000u64 }))["kind"],
        "ok"
    );
    let sent = rpc(json!({
        "op": "handle-request",
        "replica": 1,
        "request": {
            "method": "POST",
            "path": "/m/send",
            "headers": { "x-snapback-persona": "alice" },
            "body": json!({ "args": { "conversationId": "conv-1", "body": "hello-frozen" } }).to_string()
        }
    }));
    assert_eq!(sent["response"]["status"], 200, "{sent}");
    let sent_body: Json = serde_json::from_str(sent["response"]["body"].as_str().unwrap()).unwrap();
    assert_eq!(sent_body["state"], "sent");

    // 4. Query `thread` as alice and verify frozen timestamp matches 1700000005000.
    let thread = rpc(json!({
        "op": "handle-request",
        "replica": 1,
        "request": {
            "method": "POST",
            "path": "/q/thread",
            "headers": { "x-snapback-persona": "alice" },
            "body": json!({ "args": { "conversationId": "conv-1" } }).to_string()
        }
    }));
    assert_eq!(thread["response"]["status"], 200, "{thread}");
    let thread_body: Json =
        serde_json::from_str(thread["response"]["body"].as_str().unwrap()).unwrap();
    assert_eq!(thread_body["complete"], true);
    assert_eq!(thread_body["data"][0]["body"], "hello-frozen");
    assert_eq!(thread_body["data"][0]["at"], 1700000005000i64);

    // 5. Snapshot before revoking alice's membership.
    let snap = rpc(json!({ "op": "snapshot" }));
    assert_eq!(snap["kind"], "snapshot");
    let snap_id = snap["id"].as_u64().expect("snapshot id");

    // 6. Revoke alice's membership row directly in SQLite -> real Quarry rule refuses `send`.
    let revoke = rpc(json!({
        "op": "inject-fault",
        "fault": { "fault": "revoke-scope", "scope": "delete:memberships:mem-1", "subject": "dev:alice" }
    }));
    assert_eq!(revoke["kind"], "ok", "{revoke}");

    // 7. Server crash/restart reopens SQLite with the deletion preserved.
    let crash = rpc(json!({
        "op": "inject-fault",
        "fault": { "fault": "server-crash-restart" }
    }));
    assert_eq!(crash["kind"], "ok", "{crash}");

    let denied = rpc(json!({
        "op": "handle-request",
        "replica": 1,
        "request": {
            "method": "POST",
            "path": "/m/send",
            "headers": { "x-snapback-persona": "alice" },
            "body": json!({ "args": { "conversationId": "conv-1", "body": "after-revoke" } }).to_string()
        }
    }));
    assert_eq!(denied["response"]["status"], 400, "{denied}");
    let denied_body: Json =
        serde_json::from_str(denied["response"]["body"].as_str().unwrap()).unwrap();
    assert_eq!(denied_body["state"], "failed");
    assert_eq!(denied_body["why"]["code"], "NOT_MEMBER");

    // 8. Restore pre-revocation snapshot -> alice can send again deterministically.
    let restored = rpc(json!({ "op": "restore", "id": snap_id }));
    assert_eq!(restored["kind"], "ok", "{restored}");
    let sent_again = rpc(json!({
        "op": "handle-request",
        "replica": 1,
        "request": {
            "method": "POST",
            "path": "/m/send",
            "headers": { "x-snapback-persona": "alice" },
            "body": json!({ "args": { "conversationId": "conv-1", "body": "after-restore" } }).to_string()
        }
    }));
    assert_eq!(sent_again["response"]["status"], 200, "{sent_again}");
    let sent_again_body: Json =
        serde_json::from_str(sent_again["response"]["body"].as_str().unwrap()).unwrap();
    assert_eq!(sent_again_body["state"], "sent");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[test]
fn init_and_new_exact_scaffold_valid_project_and_sim_runs_cleanly() {
    let base = std::env::temp_dir().join(format!(
        "snapback4-init-exact-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let init_dir = base.join("my-todos");
    let new_dir = base.join("new-todos");

    // 1. `snapback4 init <dir> --exact --no-install`
    let init_out = Command::new(bin())
        .args(["init", init_dir.to_str().unwrap(), "--exact", "--no-install"])
        .output()
        .expect("run snapback4 init --exact");
    assert!(
        init_out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );

    for rel in [
        "snapback/schema.q",
        "snapback/generated/schema.exact.json",
        "snapback/generated/package.json",
        "app.json",
        "package.json",
        "app.contract",
        "app.test.contract",
        "README.md",
        ".gitignore",
    ] {
        assert!(
            init_dir.join(rel).is_file(),
            "expected scaffolded file {}",
            rel
        );
    }

    // 2. Verify generated Exact3 schema descriptor is valid and matches starter schema.
    let schema_text = std::fs::read_to_string(init_dir.join("snapback/generated/schema.exact.json"))
        .expect("read schema.exact.json");
    let schema_json: Json = serde_json::from_str(&schema_text).expect("valid schema.exact.json");
    assert_eq!(schema_json["kind"], "schema");
    assert_eq!(schema_json["name"], "my-todos");
    assert_eq!(
        schema_json["compatibility"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(schema_json["shapes"]["Todos"]["title"], "string");
    assert_eq!(schema_json["shapes"]["Todos"]["done"], "bool");
    assert_eq!(schema_json["shapes"]["Todos"]["pending"], "option<bool>");
    assert!(schema_json["sources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "list"));
    assert!(schema_json["mutations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["name"] == "add"));

    // 3. Verify package.json and app.json wiring.
    let pkg: Json = serde_json::from_str(
        &std::fs::read_to_string(init_dir.join("package.json")).expect("read package.json"),
    )
    .expect("valid package.json");
    assert!(pkg["dependencies"]["snapback4-exact"].is_string());
    assert!(pkg["scripts"]["schema"]
        .as_str()
        .unwrap()
        .contains("--format exact"));
    assert!(pkg["scripts"]["verify"]
        .as_str()
        .unwrap()
        .contains("exact verify"));

    let app_json: Json = serde_json::from_str(
        &std::fs::read_to_string(init_dir.join("app.json")).expect("read app.json"),
    )
    .expect("valid app.json");
    assert_eq!(app_json["id"], "dev.snapback.my-todos");

    let contract_src =
        std::fs::read_to_string(init_dir.join("app.contract")).expect("read app.contract");
    assert!(contract_src.contains("./snapback/generated/schema.exact.json"));
    assert!(contract_src.contains(".slice(0, 50)"));

    // 4. Verify `snapback4 sim <tmp>` responds to provenance + reset cleanly.
    let mut sim = Command::new(bin())
        .args([
            "sim",
            init_dir.to_str().unwrap(),
            "--clock",
            "1700000000000",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn snapback4 sim on scaffolded project");
    let mut stdin = sim.stdin.take().unwrap();
    let mut stdout = BufReader::new(sim.stdout.take().unwrap());

    let mut rpc = |req: Json| -> Json {
        writeln!(stdin, "{}", req).unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        let n = stdout.read_line(&mut line).unwrap();
        assert!(n > 0, "sim closed stdout unexpectedly");
        serde_json::from_str(line.trim()).expect("valid reply json")
    };

    let prov = rpc(json!({ "op": "provenance" }));
    assert_eq!(prov["kind"], "provenance");
    assert_eq!(prov["provenance"]["name"], "snapback4-sim");
    assert_eq!(prov["provenance"]["frozen_clock"], true);

    let reset = rpc(json!({ "op": "reset", "seed": 1, "clock_ms": 1700000000000u64 }));
    assert_eq!(reset["kind"], "ok", "{reset}");

    drop(stdin);
    let sim_status = sim.wait().unwrap();
    assert!(sim_status.success());

    // 5. `snapback4 new <dir> --exact --no-install` also succeeds and writes the starter.
    let new_out = Command::new(bin())
        .args(["new", new_dir.to_str().unwrap(), "--exact", "--no-install"])
        .output()
        .expect("run snapback4 new --exact");
    assert!(
        new_out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&new_out.stdout),
        String::from_utf8_lossy(&new_out.stderr)
    );
    assert!(new_dir.join("snapback/generated/schema.exact.json").is_file());
    assert!(new_dir.join("app.contract").is_file());

    let _ = std::fs::remove_dir_all(&base);
}
