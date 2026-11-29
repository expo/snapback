//! SQLite-only gate reading for LLP 3000.042 §2. The scale seed is generated
//! by witness/lib.mjs and is delivered by the same wire path as run-devices.
//! Build with LIBSQLITE3_FLAGS including -DSQLITE_ENABLE_STMT_SCANSTATUS=1
//! and pass --cfg sqlite_scanstats to cargo rustc after its -- separator.
#[path = "device_sqlite_reading/trace.rs"]
mod trace;

use serde::Deserialize;
use serde_json::{Value as Json, json};
use snapback4_core::{Context, Engine, Value, WriteState, wire};
use snapback4_device::native::Device;
use snapback4_difftest::devices::{self, Dev, Server};
use std::{collections::BTreeMap, env, fs, path::Path};

const VIEWER: &str = "dev:bob";
const CLOCK: i64 = 1_800_000_000_000;

#[derive(Deserialize)]
struct SeedRow {
    table: String,
    row: Json,
}

struct Probe {
    device: Device,
    measure_snapshots: bool,
}

impl Dev for Probe {
    fn call_text(&mut self, request: &str) -> Json {
        if self.measure_snapshots && request.contains(r#""op":"apply""#) {
            let input: Json = serde_json::from_str(request).unwrap();
            let page = &input["page"];
            if page["snapshot_catchup"] == true && page["more"] == false {
                return trace::measure("initial_snapshot_publish", || {
                    self.device.call_text(request)
                });
            }
            if page["snapshot"] == true && input["first"] == true {
                return trace::measure("initial_snapshot_first", || self.device.call_text(request));
            }
        }
        self.device.call_text(request)
    }

    fn read(
        &mut self,
        name: &str,
        viewer: &str,
        args: &Json,
        now: i64,
    ) -> (
        Result<snapback4_core::QueryOutcome, snapback4_core::Refusal>,
        bool,
        bool,
    ) {
        self.device.read(name, viewer, args, now)
    }
}

fn ok(dev: &mut dyn Dev, input: Json) -> Json {
    let result = dev.call_text(&input.to_string());
    result
        .get("ok")
        .unwrap_or_else(|| panic!("{} refused: {result}", input["op"]))
        .clone()
}

fn measured(dev: &mut dyn Dev, label: &str, input: Json) -> Json {
    trace::measure(label, || ok(dev, input))
}

fn server(seed: Vec<SeedRow>) -> Server {
    let source = include_str!("../../../../apps/chat/snapback/schema.q");
    let bound = snapback4_lang::compile(&[("schema.q".into(), source.into())]);
    assert!(bound.diagnostics.is_empty(), "{:?}", bound.diagnostics);
    let mut engine = Engine::memory(
        bound.schema.clone(),
        bound.programs.iter().map(|p| p.program.clone()),
    )
    .unwrap();
    let rows = seed.into_iter().map(|entry| {
        let row =
            wire::row_from_json(bound.schema.table(&entry.table).unwrap(), &entry.row).unwrap();
        (entry.table, row)
    });
    engine.seed_at(rows, CLOCK).unwrap();
    let backend = json!({
        "generation": engine.generation(),
        "schema": bound.schema.public_projection(),
        "programs": snapback4_lang::emit::backend_programs(&bound),
    })
    .to_string();
    let store_id = engine.store().store_identity().unwrap().unwrap();
    Server {
        engine,
        backend,
        store_id,
    }
}

fn page(dev: &mut dyn Dev, server: &mut Server, replace: bool, limit: usize, now: i64) -> Json {
    let state = ok(dev, json!({"op": "sync_state"}));
    let pending: Vec<String> = serde_json::from_value(state["pending_ids"].clone()).unwrap();
    let from = if replace {
        0
    } else {
        state["transfer_watermark"].as_u64().unwrap()
    };
    let mut page = if replace {
        devices::snapshot_reply(server, VIEWER, None, limit, now, &pending)
    } else {
        devices::stream_reply(server, VIEWER, from, limit, now, &pending)
    }
    .unwrap();
    for field in [
        "send_revision",
        "pending_through",
        "pending_complete",
        "pending_bound",
    ] {
        page[field] = state[field].clone();
    }
    page["requested_watermark"] = json!(from);
    page["captured_watermark"] = state["watermark"].clone();
    page["captured_restore_watermark"] = state["restore_watermark"].clone();
    page["captured_restore_images_at"] = state["restore_images_at"].clone();
    let observed = ok(dev, json!({"op": "observe_store", "page": page}));
    assert_eq!(observed["reset"], false, "{observed}");
    page["send_revision"] = observed["send_revision"].clone();
    page["stage_snapshot"] = json!(replace);
    page
}

fn edits(server: &mut Server, start: usize, count: usize, now: i64) {
    for m in (start..).filter(|m| m % 2 == 0).take(count) {
        let args = BTreeMap::from([
            ("messageId".into(), Value::Id(format!("c000-msg{m:05}"))),
            ("body".into(), Value::String(format!("edited message {m}"))),
        ]);
        let result = server
            .engine
            .mutate("edit", None, Context::new(VIEWER, args).at(now))
            .unwrap();
        assert!(
            matches!(result.state, WriteState::Sent { .. }),
            "{:?}",
            result.state
        );
    }
}

fn main() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let reads_only = args.get(2).is_some_and(|arg| arg == "--reads-only");
    assert!(
        args.len() == 2 || (args.len() == 3 && reads_only),
        "usage: device-sqlite-reading SCALE-SEED.json NEW-DIR [--reads-only]"
    );
    let seed: Vec<SeedRow> = serde_json::from_reader(fs::File::open(&args[0]).unwrap()).unwrap();
    let messages = seed.iter().filter(|row| row.table == "messages").count();
    assert!(
        seed.iter().any(|row| row.row["id"] == "c000-msg00200"),
        "fixture needs at least 201 messages per group"
    );
    let dir = Path::new(&args[1]);
    fs::create_dir(dir).unwrap();
    let path = dir.join("device.sqlite");

    // Preupdate counts logical deletes but disables SQLite's truncate
    // shortcut. The control retains its normal plan for statement/read counts.
    trace::install(!reads_only);
    let mut server = server(seed);
    let mut probe = trace::measure("initial_open", || Probe {
        device: Device::open(&path, Some(serde_json::from_str(&server.backend).unwrap())).unwrap(),
        measure_snapshots: true,
    });
    devices::acquire(&mut probe, &mut server, VIEWER, 500, CLOCK).unwrap();
    drop(probe);

    let mut dev = trace::measure("open_acquired", || Device::open(&path, None).unwrap());
    let list = measured(
        &mut dev,
        "thread_50",
        json!({
            "op": "query", "name": "thread", "viewer": VIEWER,
            "args": {"conversationId": "c000", "c": null}, "now": CLOCK,
        }),
    );
    assert_eq!(list["data"].as_array().unwrap().len(), 50);
    assert_eq!(list["unknown"], false);
    assert!(list["next"].is_string());

    let admitted = measured(
        &mut dev,
        "admit_send",
        json!({
            "op": "admit",
            "entry": {
                "id": "reading-send", "seq": 0, "op": "send", "predictable": true, "now": CLOCK + 1,
                "viewer": VIEWER, "args": {"conversationId": "c000", "body": "SQLite reading"},
            },
        }),
    );
    let predicted = admitted["predicted"].as_array().unwrap();
    assert_eq!(predicted.len(), 2, "{admitted}");
    assert!(
        predicted
            .iter()
            .any(|key| key.as_str().unwrap().starts_with("messages/")),
        "{admitted}"
    );
    assert!(
        predicted
            .iter()
            .any(|key| key.as_str().unwrap().starts_with("messageCounts/")),
        "{admitted}"
    );
    let ids: Vec<String> = serde_json::from_value(admitted["new_ids"].clone()).unwrap();
    let args = BTreeMap::from([
        ("conversationId".into(), Value::Id("c000".into())),
        ("body".into(), Value::String("SQLite reading".into())),
    ]);
    let sent = server
        .engine
        .mutate(
            "send",
            Some("reading-send"),
            Context::new(VIEWER, args).at(CLOCK + 1).with_ids(ids),
        )
        .unwrap();
    let WriteState::Sent { seq, .. } = sent.state else {
        panic!("send refused: {:?}", sent.state);
    };
    measured(
        &mut dev,
        "settle_sent",
        json!({
            "op": "settle", "id": "reading-send", "seq": seq, "store_id": server.store_id,
        }),
    );
    devices::sync_round(&mut dev, &mut server, VIEWER, 500, CLOCK + 1).unwrap();

    for (count, start, now, label) in [
        (1, 0, CLOCK + 2, "apply_1"),
        (100, 2, CLOCK + 3, "apply_100"),
    ] {
        edits(&mut server, start, count, now);
        let p = page(&mut dev, &mut server, false, count, now);
        assert_eq!(p["events"].as_array().unwrap().len(), count, "{label}");
        let result = measured(
            &mut dev,
            label,
            json!({"op": "apply", "page": p, "first": false}),
        );
        assert_eq!(result["published"], true, "{result}");
    }

    let p = page(&mut dev, &mut server, true, 1, CLOCK + 4);
    assert_eq!(p["events"].as_array().unwrap().len(), 1);
    let result = measured(
        &mut dev,
        "replacement_snapshot_first",
        json!({"op": "apply", "page": p, "first": true}),
    );
    assert_eq!(result["published"], false, "{result}");

    println!("{}", json!({"fixture_messages": messages}));
}
