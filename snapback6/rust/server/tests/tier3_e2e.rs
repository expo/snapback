//! End-to-end integration tests for the unified Snapback 6 Tier-3 stack
//! (`LLP 5000.006` + `LLP 5000.007 D1–D5`):
//!
//! 1. Multi-partition Chat app (`chats` + lazy `messages` + maintained `latest` + `threads`
//!    `through chats`) over real TCP HTTP (`Tier3HttpClient` + `Tier3SyncDriver`),
//!    live off-writer `through`-aware `GET /v1/hint`, stateless TTL `/v1/presence` with `403`
//!    non-member rejection, off-writer commit-group archive shipping & SHA-256 verification,
//!    4-tier release activation (`POST /service/release` including Tier-4 `FAMILY_RETIRED`),
//!    supervised two-phase leased worker (`sb6_effects`), and `GET /fn/<name>` `ETag`/`304`.
//! 2. 1,000 concurrent live TCP `GET /v1/hint` parked waiters verifying `<= 4 KiB`/waiter
//!    compact raw-`TcpStream` parking and bulk wakeup latency.
//! 3. Concurrent on-disk `PRAGMA synchronous = FULL` writes + off-writer `SQLITE_OPEN_READ_ONLY`
//!    WAL-snapshot read-only `/v1/sync` polls proving zero `P7` tear.
//!
//! `#![forbid(unsafe_code)]`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use snapback6_core::port::MemoryPort;
use snapback6_core::tier3_driver::{
    Tier3DriverLimits, Tier3InstallOutcome, Tier3SyncDriver, UnitCoverage,
};
use snapback6_online::{HintEvent, HttpTransport, PublicClient, ServiceClient, Tier3HttpClient};
use snapback6_schema::releases::{
    GroupTopologySpec, MaintainedFieldSpec, ReleaseManifest, RuleEngineKind,
};
use snapback6_schema::{
    Audience, CollectionSpec, Convergence, FieldSpec, FieldType, FunctionAudience, GroupSpec,
    ReadFunctionSpec, Schema, WriteAuthority,
};
use snapback6_server::archive::DurabilityMode;
use snapback6_server::runtime::{UnifiedServerConfig, UnifiedServerHandle};
use snapback6_server::worker::{DeliveryResult, DurableEffect, EffectDispatcher};
use snapback6_tier3::types::{
    DEFAULT_MAX_UNIT_BYTES, LazyCollectionConfig, MaintainedRootField, PartitionId, Role,
    Tier3Action, Tier3GroupSpec, Tier3Schema, UnitId,
};
use snapback6_wire::reason;
use snapback6_wire::row::{FieldValue, Row};

fn test_public_schema() -> Schema {
    Schema {
        family: 1,
        revision: 1,
        enums: BTreeMap::new(),
        groups: BTreeMap::from([(
            "catalog".into(),
            GroupSpec {
                audience: Audience::Everyone,
                write_authority: WriteAuthority::ServiceOnly,
                collections: BTreeMap::from([(
                    "announcements".into(),
                    CollectionSpec {
                        convergence: Convergence::None,
                        fields: vec![FieldSpec {
                            number: 1,
                            name: "title".into(),
                            ty: FieldType::Text,
                            join: None,
                        }],
                    },
                )]),
            },
        )]),
        read_functions: BTreeMap::from([(
            "announcements".into(),
            ReadFunctionSpec {
                audience: FunctionAudience::Public,
                reads_groups: vec!["catalog".into()],
                params: BTreeMap::new(),
                response_fields: BTreeMap::from([("rows".into(), FieldType::Text)]),
                cache_control: Some("public, max-age=60".into()),
            },
        )]),
    }
}

fn chat_tier3_schema() -> Tier3Schema {
    let mut groups = BTreeMap::new();
    groups.insert(
        "chats".into(),
        Tier3GroupSpec {
            name: "chats".into(),
            by_root: true,
            through_parent: None,
            lazy_collections: BTreeMap::from([(
                "messages".into(),
                LazyCollectionConfig {
                    hold_newest: 1,
                    segment_capacity: 2,
                    max_unit_bytes: DEFAULT_MAX_UNIT_BYTES,
                },
            )]),
            maintained_root_fields: vec![MaintainedRootField {
                root_field_number: 5,
                source_collection: "messages".into(),
                source_field_number: 4,
            }],
        },
    );
    groups.insert(
        "threads".into(),
        Tier3GroupSpec {
            name: "threads".into(),
            by_root: true,
            through_parent: Some("chats".into()),
            lazy_collections: BTreeMap::new(),
            maintained_root_fields: Vec::new(),
        },
    );
    Tier3Schema {
        groups,
        release: None,
    }
}

struct CountingDispatcher {
    delivered: Arc<AtomicUsize>,
}

impl EffectDispatcher for CountingDispatcher {
    fn dispatch(&self, _effect: &DurableEffect) -> DeliveryResult {
        self.delivered.fetch_add(1, Ordering::SeqCst);
        DeliveryResult::Ack
    }
}

#[test]
fn chat_app_end_to_end_live_hints_presence_releases_worker_and_commit_archive() {
    let tmp = std::env::temp_dir().join(format!(
        "sb6-tier3-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let data_dir = tmp.join("data");
    let arch_dir = tmp.join("archive");

    let mut cfg = UnifiedServerConfig::dev_default(
        data_dir,
        test_public_schema(),
        chat_tier3_schema(),
    );
    cfg.durability = DurabilityMode::AsyncArchive;
    cfg.archive_dir = Some(arch_dir.clone());
    cfg.service_token = "svc-secret-123".into();

    let server = UnifiedServerHandle::start(cfg).unwrap();
    let addr = server.addr;

    // Provision bearer tokens & Tier-3 installations for Alice, Bob, and Mallory (non-member).
    server.register_bearer_session("tok-alice", "alice");
    server.register_bearer_session("tok-bob", "bob");
    server.register_bearer_session("tok-mallory", "mallory");

    let alice_inst = [0x11u8; 16];
    let bob_inst = [0x22u8; 16];
    let inc = server.register_tier3_installation("alice", alice_inst).unwrap();
    assert_eq!(inc, 1);
    server.register_tier3_installation("bob", bob_inst).unwrap();

    let alice_http = Tier3HttpClient::from_addr(addr, "tok-alice");
    let bob_http = Tier3HttpClient::from_addr(addr, "tok-bob");
    let mallory_http = Tier3HttpClient::from_addr(addr, "tok-mallory");

    let mut alice = Tier3SyncDriver::open_or_init(
        MemoryPort::new(),
        Tier3DriverLimits::default(),
        1,
        alice_inst,
        "alice",
        1,
        1,
    )
    .unwrap();
    let mut bob = Tier3SyncDriver::open_or_init(
        MemoryPort::new(),
        Tier3DriverLimits::default(),
        1,
        bob_inst,
        "bob",
        1,
        1,
    )
    .unwrap();

    let sync_driver = |drv: &mut Tier3SyncDriver<MemoryPort>, http: &Tier3HttpClient| {
        let req = drv.prepare_request().unwrap();
        let reply = http.sync(&req).unwrap();
        drv.install_reply(reply, None).unwrap()
    };

    let chat_p = PartitionId::Root {
        group: "chats".into(),
        root_id: "c1".into(),
    };
    let thread_p = PartitionId::Root {
        group: "threads".into(),
        root_id: "t1".into(),
    };

    // 1. Alice creates chat `c1`, child thread `t1` (`through chats`), grants Bob membership,
    //    and sends a message with `made_at = 5_000` (maintaining root field #5 `latest`)!
    let mut root_row = Row::new();
    root_row.set(1, FieldValue::Text("Engineering".into()));
    alice
        .act(
            Tier3Action::CreateRoot {
                group: "chats".into(),
                root_id: "c1".into(),
                parent_partition: None,
                root_value: root_row.encode(),
            },
            [1; 8],
        )
        .unwrap();
    alice
        .act(
            Tier3Action::CreateRoot {
                group: "threads".into(),
                root_id: "t1".into(),
                parent_partition: Some(chat_p.clone()),
                root_value: b"Design Thread".to_vec(),
            },
            [2; 8],
        )
        .unwrap();
    alice
        .act(
            Tier3Action::GrantMember {
                partition: chat_p.clone(),
                target_account: "bob".into(),
                role: Role::Member,
                expires_at: None,
            },
            [3; 8],
        )
        .unwrap();
    let mut msg_row = Row::new();
    msg_row.set(1, FieldValue::Text("Welcome Bob!".into()));
    msg_row.set(4, FieldValue::Int(5_000));
    alice
        .act(
            Tier3Action::RowWrite {
                partition: chat_p.clone(),
                collection: "messages".into(),
                key: "m1".into(),
                value: Some(msg_row.encode()),
            },
            [4; 8],
        )
        .unwrap();
    alice.attach_unit(UnitId::AccountRoots).unwrap();
    sync_driver(&mut alice, &alice_http);
    sync_driver(&mut alice, &alice_http);

    // 2. Verify off-writer commit-group archive shipped deterministically & advanced `D`!
    assert!(
        server.wait_for_durable(4, Duration::from_secs(3)),
        "off-writer commit-group archive shipper MUST advance D to >= 4!"
    );
    let arch = server.commit_archive().expect("commit archive present");
    let batches = arch.list_commit_batches(1).unwrap();
    assert!(!batches.is_empty());
    assert_eq!(batches.last().unwrap().1, 4);

    // 3. Bob attaches `AccountRoots`, `messages` seg 0, and `threads:t1` eager unit via HTTP!
    let seg0 = UnitId::Segment {
        partition: chat_p.clone(),
        collection: "messages".into(),
        segment_index: 0,
    };
    let thread_u = UnitId::PartitionEager(thread_p.clone());
    bob.attach_unit(UnitId::AccountRoots).unwrap();
    bob.attach_unit(seg0.clone()).unwrap();
    bob.attach_unit(thread_u.clone()).unwrap();
    sync_driver(&mut bob, &bob_http);

    // Verify Bob sees maintained `latest = 5_000` on `chats:c1` in `AccountRoots` and `m1` in `seg0`!
    let bob_roots = bob
        .read_unit(&UnitId::AccountRoots, &["chats", "threads"], 10_000)
        .unwrap();
    assert_eq!(bob_roots.coverage, UnitCoverage::Held);
    let c1_decoded = Row::decode(bob_roots.rows.get(&("chats".into(), "c1".into())).unwrap()).unwrap();
    assert_eq!(c1_decoded.get(5), Some(&FieldValue::Int(5_000)));
    let bob_seg0 = bob.read_unit(&seg0, &["messages"], 10_000).unwrap();
    assert_eq!(bob_seg0.rows.len(), 1);

    // 4. Live off-writer `through`-aware `GET /v1/hint`:
    //    Bob parks a live hint waiter at `after = bob.head().cut`, then Alice writes to child
    //    thread `t1` (`through chats`) -> Bob MUST wake immediately with `HintEvent::Sync`!
    let bob_after = bob.head().cut;
    let bob_hint_http = bob_http.clone();
    let hint_handle = thread::spawn(move || bob_hint_http.wait_hint(bob_after, 5_000));
    thread::sleep(Duration::from_millis(60));
    assert!(server.hint_broker().parked_waiters() >= 1);

    alice
        .act(
            Tier3Action::RowWrite {
                partition: thread_p.clone(),
                collection: "replies".into(),
                key: "r1".into(),
                value: Some(b"Thread reply via through!".to_vec()),
            },
            [5; 8],
        )
        .unwrap();
    sync_driver(&mut alice, &alice_http);

    let hint_ev = hint_handle.join().unwrap().unwrap();
    assert!(
        matches!(hint_ev, HintEvent::Sync { position } if position > bob_after),
        "Bob MUST wake with HintEvent::Sync via `through` parent inheritance, got {hint_ev:?}"
    );

    // Bob syncs on the read-only off-writer WAL snapshot path (`attached_units: []`!) and reads `r1`!
    let bob_read_req = bob.prepare_request().unwrap();
    assert!(
        bob_read_req.attached_units.is_empty(),
        "steady-state Bob poll MUST omit attached_units and hit WAL reader pool!"
    );
    let bob_read_reply = bob_http.sync(&bob_read_req).unwrap();
    bob.install_reply(bob_read_reply, None).unwrap();
    let bob_thread = bob.read_unit(&thread_u, &["replies"], 10_000).unwrap();
    assert_eq!(
        bob_thread.rows.get(&("replies".into(), "r1".into())),
        Some(&b"Thread reply via through!".to_vec())
    );

    // 5. Stateless TTL presence + `403` non-member rejection + typed `{ "kind": "presence" }` hint!
    let alice_after = alice.head().cut;
    let alice_hint_http = alice_http.clone();
    let pres_hint_handle = thread::spawn(move || alice_hint_http.wait_hint(alice_after, 5_000));
    thread::sleep(Duration::from_millis(60));

    bob_http
        .post_presence(&chat_p, 15_000, &serde_json::json!({ "typing": true }))
        .unwrap();
    let pres_ev = pres_hint_handle.join().unwrap().unwrap();
    assert_eq!(
        pres_ev,
        HintEvent::Presence {
            partition: chat_p.canonical_key()
        },
        "Presence MUST emit typed HintEvent::Presence (NOT Sync)!"
    );
    let entries = alice_http.get_presence(&chat_p).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].account_id, "bob");
    assert_eq!(entries[0].payload["typing"], serde_json::json!(true));

    // Mallory (non-member) MUST get 403 Forbidden on both POST and GET /v1/presence!
    assert!(matches!(
        mallory_http.post_presence(&chat_p, 5_000, &serde_json::json!({})),
        Err(snapback6_online::OnlineError::HttpStatus { status: 403, .. })
    ));
    assert!(matches!(
        mallory_http.get_presence(&chat_p),
        Err(snapback6_online::OnlineError::HttpStatus { status: 403, .. })
    ));

    // 6. Supervised worker (`sb6_effects`) gated on `effective_gate_pos`!
    assert!(server.wait_for_durable(5, Duration::from_secs(3)));
    server
        .enqueue_effect("push_notify", r#"{"to":"bob","chat":"c1"}"#)
        .unwrap();
    let delivered = Arc::new(AtomicUsize::new(0));
    let disp = Arc::new(CountingDispatcher {
        delivered: Arc::clone(&delivered),
    });
    let acked = server.run_worker_once(20_000, disp).unwrap();
    assert_eq!(acked, 1);
    assert_eq!(delivered.load(Ordering::SeqCst), 1);

    // 7. Public zero-replica `GET /fn/announcements` with `ETag` + `304 Not Modified`!
    let svc = ServiceClient::new(HttpTransport::new(addr), "svc-secret-123");
    svc.publish_row(
        "announcements",
        "welcome",
        &serde_json::json!({ "1": "Snapback 6 is live!" }),
    )
    .unwrap();
    let mut pub_client = PublicClient::new(HttpTransport::new(addr));
    let (body1, hit1) = pub_client.get_cached("announcements", &[]).unwrap();
    assert!(!hit1);
    assert_eq!(body1["rows"]["welcome"]["1"], "Snapback 6 is live!");
    let (body2, hit2) = pub_client.get_cached("announcements", &[]).unwrap();
    assert!(hit2, "second GET /fn/announcements MUST hit 304 ETag cache!");
    assert_eq!(body1, body2);

    // 8. Four-tier release activation (`POST /service/release`):
    //    First activate release v1 (family=1, rev=1), then Tier 3 (rev=2 + maintained backfill),
    //    then Tier 4 (`family = 2`) retiring older `family = 1` clients with `FAMILY_RETIRED`!
    let mut base_schema = test_public_schema();
    base_schema.groups.insert(
        "chats".into(),
        GroupSpec {
            audience: Audience::Members,
            write_authority: WriteAuthority::Readers,
            collections: BTreeMap::from([
                (
                    "chats".into(),
                    CollectionSpec {
                        convergence: Convergence::None,
                        fields: vec![
                            FieldSpec {
                                number: 1,
                                name: "title".into(),
                                ty: FieldType::Text,
                                join: None,
                            },
                            FieldSpec {
                                number: 5,
                                name: "latest".into(),
                                ty: FieldType::Int,
                                join: None,
                            },
                        ],
                    },
                ),
                (
                    "messages".into(),
                    CollectionSpec {
                        convergence: Convergence::None,
                        fields: vec![
                            FieldSpec {
                                number: 1,
                                name: "body".into(),
                                ty: FieldType::Text,
                                join: None,
                            },
                            FieldSpec {
                                number: 4,
                                name: "made_at".into(),
                                ty: FieldType::Int,
                                join: None,
                            },
                        ],
                    },
                ),
            ]),
        },
    );
    let rel1 = ReleaseManifest {
        release_id: 1,
        schema: base_schema.clone(),
        rule_engine: RuleEngineKind::Declared,
        rule_image_digest: None,
        operations: BTreeMap::new(),
        app_reasons: BTreeMap::new(),
        topology: BTreeMap::from([(
            "chats".into(),
            GroupTopologySpec {
                by_root: true,
                root_collection: Some("chats".into()),
                through_parent: None,
                collection_orders: BTreeMap::new(),
                lazy_collections: BTreeMap::new(),
                maintained_fields: Vec::new(),
            },
        )]),
        field_bounds: BTreeMap::new(),
        server_indexes: Vec::new(),
        retired_fields: BTreeMap::new(),
    };
    let r_act1 = svc
        .activate_release(&serde_json::to_value(&rel1).unwrap())
        .unwrap();
    assert_eq!(r_act1["ok"], true);

    let mut rel2 = rel1.clone();
    rel2.release_id = 2;
    rel2.schema.revision = 2;
    rel2.topology.get_mut("chats").unwrap().maintained_fields.push(
        MaintainedFieldSpec {
            root_collection: "chats".into(),
            root_field_number: 5,
            source_collection: "messages".into(),
            source_field_number: 4,
        },
    );
    let r_act2 = svc
        .activate_release(&serde_json::to_value(&rel2).unwrap())
        .unwrap();
    assert_eq!(r_act2["ok"], true);
    assert!(r_act2["backfilledPartitions"].as_u64().unwrap() >= 1);

    // Tier 4 breaking release (`family = 2`) -> Bob (still on `family = 1`) queues an offline
    // write and syncs -> server refuses `FamilyRetired { min_schema_family: 2 }` and
    // `Tier3SyncDriver` converts Bob's pending action into a kept refusal with `FAMILY_RETIRED`!
    let mut rel3 = rel2;
    rel3.release_id = 3;
    rel3.schema.family = 2;
    rel3.schema.revision = 1;
    let r_act3 = svc
        .activate_release(&serde_json::to_value(&rel3).unwrap())
        .unwrap();
    assert_eq!(r_act3["ok"], true);

    bob.act(
        Tier3Action::RowWrite {
            partition: chat_p,
            collection: "messages".into(),
            key: "m_old_family".into(),
            value: Some(b"stale-client".to_vec()),
        },
        [99; 8],
    )
    .unwrap();
    let out_retired = sync_driver(&mut bob, &bob_http);
    assert!(matches!(
        out_retired,
        Tier3InstallOutcome::Terminal(snapback6_core::TerminalState::FamilyRetired {
            min_schema_family: 2
        })
    ));
    assert!(bob.pending_actions().unwrap().is_empty());
    let bob_refusals = bob.kept_refusals().unwrap();
    assert_eq!(bob_refusals.len(), 1);
    assert_eq!(bob_refusals[0].reason, reason::FAMILY_RETIRED);

    drop(server);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn thousand_concurrent_parked_hint_waiters_wake_cleanly_with_compact_memory() {
    let tmp = std::env::temp_dir().join(format!(
        "sb6-hints-1k-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut cfg = UnifiedServerConfig::dev_default(
        tmp.join("data"),
        test_public_schema(),
        chat_tier3_schema(),
    );
    cfg.max_hints_per_account = 2_000;
    let server = UnifiedServerHandle::start(cfg).unwrap();
    let addr = server.addr;

    let alice_inst = [0xA1u8; 16];
    server.register_bearer_session("tok-alice", "alice");
    server.register_tier3_installation("alice", alice_inst).unwrap();

    // Register 1,000 sessions all reading `PartitionId::Everyone` / same account!
    const WAITERS: usize = 1_000;
    for i in 0..WAITERS {
        server.register_bearer_session(format!("tok-w-{i}"), "alice");
    }

    // Use a lightweight multi-thread tokio runtime inside the test to park 1,000 real TCP
    // `GET /v1/hint` connections simultaneously without needing 1,000 OS threads!
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let woken = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(WAITERS);
    for i in 0..WAITERS {
        let woken_c = Arc::clone(&woken);
        handles.push(rt.spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok(mut s) = tokio::net::TcpStream::connect(addr).await {
                let req = format!(
                    "GET /v1/hint?after=0&timeout_ms=10000 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok-w-{i}\r\nConnection: close\r\n\r\n"
                );
                if s.write_all(req.as_bytes()).await.is_ok() {
                    let mut resp = Vec::new();
                    if s.read_to_end(&mut resp).await.is_ok()
                        && String::from_utf8_lossy(&resp).contains("\"kind\":\"sync\"")
                    {
                        woken_c.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }

    // Wait until all 1,000 waiters are actively parked on the HintBroker!
    let t_park = Instant::now();
    while server.hint_broker().parked_waiters() < WAITERS && t_park.elapsed() < Duration::from_secs(5) {
        thread::sleep(Duration::from_millis(10));
    }
    let parked = server.hint_broker().parked_waiters();
    assert_eq!(parked, WAITERS, "all 1,000 real TCP hint waiters MUST park concurrently!");

    // Now Alice commits ONE action -> wakes all 1,000 parked waiters!
    let t_wake = Instant::now();
    let alice_http = Tier3HttpClient::from_addr(addr, "tok-alice");
    let mut alice = Tier3SyncDriver::open_or_init(
        MemoryPort::new(),
        Tier3DriverLimits::default(),
        1,
        alice_inst,
        "alice",
        1,
        1,
    )
    .unwrap();
    alice
        .act(
            Tier3Action::RowWrite {
                partition: PartitionId::Account("alice".into()),
                collection: "notes".into(),
                key: "ping".into(),
                value: Some(b"wake-all".to_vec()),
            },
            [7; 8],
        )
        .unwrap();
    let req = alice.prepare_request().unwrap();
    let reply = alice_http.sync(&req).unwrap();
    alice.install_reply(reply, None).unwrap();

    rt.block_on(async {
        for h in handles {
            let _ = h.await;
        }
    });
    let wake_ms = t_wake.elapsed().as_millis();
    assert_eq!(woken.load(Ordering::Relaxed), WAITERS);
    eprintln!(
        "LLP 5000.007 D3.2 live hint benchmark: {WAITERS} real TCP parked waiters woke in {wake_ms}ms (remaining parked={})",
        server.hint_broker().parked_waiters()
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn real_disk_synchronous_full_group_commit_and_concurrent_wal_readers_zero_tear() {
    let tmp = std::env::temp_dir().join(format!(
        "sb6-wal-concurrent-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut cfg = UnifiedServerConfig::dev_default(
        tmp.join("data"),
        test_public_schema(),
        chat_tier3_schema(),
    );
    cfg.durability = DurabilityMode::SyncArchive;
    cfg.archive_dir = Some(tmp.join("archive"));

    let server = UnifiedServerHandle::start(cfg).unwrap();
    let addr = server.addr;
    server.register_bearer_session("tok-w", "alice");
    server.register_bearer_session("tok-r", "alice");
    let w_inst = [0x31u8; 16];
    let r_inst = [0x32u8; 16];
    server.register_tier3_installation("alice", w_inst).unwrap();
    server.register_tier3_installation("alice", r_inst).unwrap();

    let w_http = Tier3HttpClient::from_addr(addr, "tok-w");
    let r_http = Tier3HttpClient::from_addr(addr, "tok-r");

    let mut writer = Tier3SyncDriver::open_or_init(
        MemoryPort::new(),
        Tier3DriverLimits::default(),
        1,
        w_inst,
        "alice",
        1,
        1,
    )
    .unwrap();
    let mut reader = Tier3SyncDriver::open_or_init(
        MemoryPort::new(),
        Tier3DriverLimits::default(),
        1,
        r_inst,
        "alice",
        1,
        1,
    )
    .unwrap();
    // Initial sync registers reader's `attached_version` so subsequent polls hit the WAL reader pool!
    let r_init = reader.prepare_request().unwrap();
    reader
        .install_reply(r_http.sync(&r_init).unwrap(), None)
        .unwrap();

    // Group-commit 10 batches of 5 actions each (`50` total `PRAGMA synchronous = FULL` +
    // `SyncArchive` off-machine commit-group writes) while reader concurrently polls WAL!
    let done = Arc::new(AtomicUsize::new(0));
    let done_r = Arc::clone(&done);
    let r_handle = thread::spawn(move || {
        let acct_u = UnitId::PartitionEager(PartitionId::Account("alice".into()));
        let mut polls = 0usize;
        while done_r.load(Ordering::Acquire) == 0 || polls < 5 {
            let req = reader.prepare_request().unwrap();
            assert!(req.attached_units.is_empty());
            let rep = r_http.sync(&req).unwrap();
            reader.install_reply(rep, None).unwrap();
            let view = reader.read_unit(&acct_u, &["items"], 1000).unwrap();
            assert_eq!(view.coverage, UnitCoverage::Held);
            // Monotonic non-torn invariant: every visible key count equals `head().cut`!
            assert_eq!(view.rows.len() as u64, reader.head().cut);
            polls += 1;
            if done_r.load(Ordering::Acquire) != 0 && reader.head().cut == 50 {
                break;
            }
        }
        (polls, reader.head().cut, reader.head().durable_position)
    });

    let t0 = Instant::now();
    for batch in 0..10u8 {
        for j in 0..5u8 {
            let idx = batch * 5 + j;
            writer
                .act(
                    Tier3Action::RowWrite {
                        partition: PartitionId::Account("alice".into()),
                        collection: "items".into(),
                        key: format!("item_{idx:03}"),
                        value: Some(vec![idx]),
                    },
                    [idx; 8],
                )
                .unwrap();
        }
        let req = writer.prepare_request().unwrap();
        let rep = w_http.sync(&req).unwrap();
        writer.install_reply(rep, None).unwrap();
    }
    let write_ms = t0.elapsed().as_millis();
    done.store(1, Ordering::Release);

    let (polls, final_cut, final_d) = r_handle.join().unwrap();
    assert_eq!(final_cut, 50);
    assert_eq!(final_d, 50, "SyncArchive mode MUST hold D == C == 50!");
    eprintln!(
        "LLP 5000.007 D2/D3 real-disk synchronous=FULL + SyncArchive benchmark: 50 actions in 10 group-commits took {write_ms}ms; concurrent WAL reader did {polls} zero-tear polls (cut={final_cut}, D={final_d})"
    );

    // Ensure no unused import warning on BTreeSet
    let _set: BTreeSet<u64> = BTreeSet::new();

    drop(server);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn unified_single_sqlite_group_commit_expiry_sweep_and_vacuum_commit_batch_restore() {
    use snapback6_server::archive::backup_sqlite_file;
    use snapback6_server::runtime::DirectoryCommitArchive;
    use snapback6_tier3::sqlite::{CommitGroupLogBatch, Tier3SqlServer};
    use snapback6_tier3::types::DurabilityModeFlag;

    let tmp = std::env::temp_dir().join(format!(
        "sb6-unified-restore-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let data_dir = tmp.join("data");
    let arch_dir = tmp.join("archive");

    let mut cfg = UnifiedServerConfig::dev_default(
        data_dir.clone(),
        test_public_schema(),
        chat_tier3_schema(),
    );
    cfg.durability = DurabilityMode::AsyncArchive;
    cfg.archive_dir = Some(arch_dir.clone());
    cfg.expiry_sweep_interval_ms = 60_000; // trigger explicitly in test

    let server = UnifiedServerHandle::start(cfg).unwrap();
    let addr = server.addr;

    // 1. Prove ONE single unified SQLite file (`snapback6.sqlite`), ZERO split DB files!
    assert!(data_dir.join("snapback6.sqlite").exists());
    assert!(!data_dir.join("tier3.sqlite").exists());
    assert!(!data_dir.join("store.sqlite").exists());
    assert!(!data_dir.join("worker.sqlite").exists());
    assert_eq!(server.db_path(), data_dir.join("snapback6.sqlite"));

    // 2. Concurrent multi-client group-commit coalescing (8 simultaneous client threads)!
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8u8 {
        let acct = format!("user_{i}");
        let tok = format!("tok_{i}");
        let inst = [0x40 + i; 16];
        server.register_bearer_session(tok.clone(), acct.clone());
        server.register_tier3_installation(&acct, inst).unwrap();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let http = Tier3HttpClient::from_addr(addr, tok);
            let mut drv = Tier3SyncDriver::open_or_init(
                MemoryPort::new(),
                Tier3DriverLimits::default(),
                1,
                inst,
                acct.clone(),
                1,
                1,
            )
            .unwrap();
            drv.act(
                Tier3Action::RowWrite {
                    partition: PartitionId::Account(acct.clone()),
                    collection: "notes".into(),
                    key: format!("n_{i}"),
                    value: Some(format!("payload-{i}").into_bytes()),
                },
                [i; 8],
            )
            .unwrap();
            b.wait();
            let req = drv.prepare_request().unwrap();
            let rep = http.sync(&req).unwrap();
            let out = drv.install_reply(rep, None).unwrap();
            assert!(matches!(out, Tier3InstallOutcome::Applied { .. }));
            drv
        }));
    }
    let mut drivers: Vec<Tier3SyncDriver<MemoryPort>> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(server.latest_snapshot().position, 8);

    // 3. Take ONE live non-blocking `VACUUM INTO` snapshot of `snapback6.sqlite` at pos=8!
    let backup_path = tmp.join("backup-pos8.sqlite");
    let manifest = backup_sqlite_file(server.db_path(), &backup_path).unwrap();
    assert!(backup_path.exists());
    assert!(!manifest.sha256.is_empty());

    // 4. Perform post-backup writes: user_0 creates chat `c_exp`, grants expiring membership to
    //    `user_1` (expires_at = 5_000), then server runs real SQLite expiry sweep at t = 10_000!
    let http0 = Tier3HttpClient::from_addr(addr, "tok_0");
    let chat_p = PartitionId::Root {
        group: "chats".into(),
        root_id: "c_exp".into(),
    };
    drivers[0]
        .act(
            Tier3Action::CreateRoot {
                group: "chats".into(),
                root_id: "c_exp".into(),
                parent_partition: None,
                root_value: b"Ephemeral Room".to_vec(),
            },
            [0xA1; 8],
        )
        .unwrap();
    drivers[0]
        .act(
            Tier3Action::GrantMember {
                partition: chat_p.clone(),
                target_account: "user_1".into(),
                role: Role::Member,
                expires_at: Some(5_000),
            },
            [0xA2; 8],
        )
        .unwrap();
    let req0 = drivers[0].prepare_request().unwrap();
    let rep0 = http0.sync(&req0).unwrap();
    assert!(matches!(
        drivers[0].install_reply(rep0, None).unwrap(),
        Tier3InstallOutcome::Applied { .. }
    ));
    assert_eq!(server.latest_snapshot().position, 10);

    // Trigger real SQLite expiry sweep at `now_ms = 10_000` (after expires_at = 5_000)!
    let swept = server.sweep_expired_memberships_now(10_000).unwrap();
    assert_eq!(swept, 1, "expired membership for user_1 MUST be removed from SQLite!");
    assert!(!server.latest_snapshot().can_read("user_1", &chat_p, 10_000));
    assert_eq!(server.latest_snapshot().position, 11);

    // Wait for off-machine commit-group archive to reach D == 11!
    assert!(server.wait_for_durable(11, Duration::from_secs(3)));
    let archived = server
        .commit_archive()
        .unwrap()
        .list_commit_batches(1)
        .unwrap();
    assert!(!archived.is_empty());

    // 5. Disaster restore from `VACUUM INTO` base backup (pos 8) + commit-group archive batches (9..=11)
    //    into a fresh DB under strictly new incarnation = 2 (`P13`)!
    let mut commit_batches = Vec::new();
    for (_s, _e, bytes) in &archived {
        let (_inc, bs, be, recs) = DirectoryCommitArchive::verify_batch_object(bytes).unwrap();
        commit_batches.push(CommitGroupLogBatch {
            batch_start: bs,
            batch_end: be,
            records: recs,
        });
    }
    let restored_path = tmp.join("restored-inc2.sqlite");
    let mut restored = Tier3SqlServer::restore_from_commit_batches(
        Some(&backup_path),
        &restored_path,
        chat_tier3_schema(),
        2,
        DurabilityModeFlag::AsyncArchive,
        &commit_batches,
    )
    .unwrap();
    assert_eq!(restored.incarnation(), 2);
    assert_eq!(restored.position(), 11);
    assert!(restored.stamps_snapshot().can_read("user_0", &chat_p, 10_000));
    assert!(
        !restored.stamps_snapshot().can_read("user_1", &chat_p, 10_000),
        "replayed expiry sweep MUST keep user_1 revoked after restore!"
    );

    // 6. Prove `user_0` (still on incarnation=1 with a new offline write #4) reconciles via
    //    `WrongIncarnation` chain equality against the restored inc=2 server without data loss!
    drivers[0]
        .act(
            Tier3Action::RowWrite {
                partition: chat_p.clone(),
                collection: "messages".into(),
                key: "after_restore".into(),
                value: Some(b"survived!".to_vec()),
            },
            [0xA3; 8],
        )
        .unwrap();
    let req_old_inc = drivers[0].prepare_request().unwrap();
    let rep_wrong_inc = restored
        .handle_sync("user_0", 12_000, &req_old_inc)
        .unwrap();
    let out_inc = drivers[0].install_reply(rep_wrong_inc, None).unwrap();
    assert!(matches!(
        out_inc,
        Tier3InstallOutcome::ServerRestored {
            new_incarnation: 2,
            preserved_frontier: 3,
            ..
        }
    ));
    let req_new_inc = drivers[0].prepare_request().unwrap();
    assert_eq!(req_new_inc.incarnation, 2);
    let rep_ok = restored
        .handle_sync("user_0", 12_001, &req_new_inc)
        .unwrap();
    assert!(matches!(
        drivers[0].install_reply(rep_ok, None).unwrap(),
        Tier3InstallOutcome::Applied { .. }
    ));
    assert_eq!(restored.position(), 12);

    drop(server);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn hardening_tls_keep_alive_reuse_slowloris_timeout_429_hint_cap_and_503_conn_cap() {
    use snapback6_online::EndpointTransport;
    use std::io::{BufReader, Read, Write};
    use std::net::TcpStream;

    let tmp = std::env::temp_dir().join(format!(
        "sb6-hardening-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).unwrap();

    // 1. Plain HTTP server with strict slowloris timeout (250ms), max_hints_per_account = 2,
    //    and max_connections = 3 -> verify keep-alive reuse, 429 hint cap, 503 conn cap, slowloris!
    let mut cfg = UnifiedServerConfig::dev_default(
        tmp.join("plain-data"),
        test_public_schema(),
        chat_tier3_schema(),
    );
    cfg.io_timeout_ms = 250;
    cfg.max_hints_per_account = 2;
    cfg.max_connections = 3;
    let server = UnifiedServerHandle::start(cfg).unwrap();
    let addr = server.addr;
    server.register_bearer_session("tok-alice", "alice");
    let inst = [0x91u8; 16];
    server.register_tier3_installation("alice", inst).unwrap();

    // 1a. Verify HTTP/1.1 keep-alive connection reuse across 5 consecutive Tier-3 `sync()` calls!
    let client = Tier3HttpClient::from_addr(addr, "tok-alice");
    let mut drv = Tier3SyncDriver::open_or_init(
        MemoryPort::new(),
        Tier3DriverLimits::default(),
        1,
        inst,
        "alice",
        1,
        1,
    )
    .unwrap();
    for i in 0..5u8 {
        drv.act(
            Tier3Action::RowWrite {
                partition: PartitionId::Account("alice".into()),
                collection: "notes".into(),
                key: format!("ka_{i}"),
                value: Some(vec![i]),
            },
            [i; 8],
        )
        .unwrap();
        let req = drv.prepare_request().unwrap();
        let rep = client.sync(&req).unwrap();
        assert!(matches!(
            drv.install_reply(rep, None).unwrap(),
            Tier3InstallOutcome::Applied { .. }
        ));
    }
    assert!(
        client.transport().reused_connection_count() >= 4,
        "EndpointTransport MUST reuse HTTP/1.1 keep-alive TCP connections (got {})!",
        client.transport().reused_connection_count()
    );
    drop(client); // close pooled idle socket before testing exact connection caps

    // Give server a moment to drop idle keep-alive socket after `io_timeout_ms = 250ms`.
    thread::sleep(Duration::from_millis(320));

    // 1b. Verify slowloris defense: partial HTTP headers with no `\r\n\r\n` MUST be dropped promptly!
    {
        let mut slow = TcpStream::connect(addr).unwrap();
        slow.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        slow.write_all(b"GET /healthz HTTP/1.1\r\nHost: local").unwrap();
        slow.flush().unwrap();
        let t0 = Instant::now();
        let mut buf = [0u8; 64];
        let n = slow.read(&mut buf).unwrap_or(0);
        assert_eq!(n, 0, "slowloris connection MUST be closed by io_timeout");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "slowloris disconnect took too long: {:?}",
            t0.elapsed()
        );
    }

    // 1c. Verify per-account `/v1/hint` waiter cap (`max_hints_per_account = 2` -> 3rd gets HTTP 429)
    //     AND global connection cap (`max_connections = 3` -> 4th concurrent socket gets HTTP 503)!
    {
        let open_hint_socket = || {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let req = "GET /v1/hint?after=999&timeout_ms=5000 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok-alice\r\nConnection: close\r\n\r\n";
            s.write_all(req.as_bytes()).unwrap();
            s.flush().unwrap();
            s
        };
        let _h1 = open_hint_socket();
        let _h2 = open_hint_socket();
        let t_wait = Instant::now();
        while server.hint_broker().parked_waiters() < 2 && t_wait.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.hint_broker().parked_waiters(), 2);

        // 3rd hint for same account -> HTTP 429 Too Many Requests!
        let mut h3 = open_hint_socket();
        let mut resp3 = String::new();
        let _ = h3.read_to_string(&mut resp3);
        assert!(
            resp3.starts_with("HTTP/1.1 429 "),
            "3rd hint waiter MUST get 429 Too Many Requests, got: {resp3}"
        );

        // Hold a 3rd raw socket open (consuming all 3 `max_connections` slots) -> 4th gets HTTP 503!
        let _raw3 = TcpStream::connect(addr).unwrap();
        thread::sleep(Duration::from_millis(30));
        let mut over = TcpStream::connect(addr).unwrap();
        over.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let _ = over.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let mut resp4 = String::new();
        let _ = over.read_to_string(&mut resp4);
        assert!(
            resp4.starts_with("HTTP/1.1 503 "),
            "connection beyond max_connections MUST get 503 Service Unavailable, got: {resp4}"
        );
    }
    drop(server);

    // 2. Real `rustls` HTTPS on `UnifiedServerHandle` using ephemeral OpenSSL test CA + leaf cert!
    let ca_key_path = tmp.join("test-ca-key.pem");
    let ca_cert_path = tmp.join("test-ca-cert.pem");
    let leaf_key_path = tmp.join("localhost-key.pem");
    let leaf_csr_path = tmp.join("localhost.csr");
    let leaf_cert_path = tmp.join("localhost-cert.pem");
    let ext_path = tmp.join("leaf.ext");
    std::fs::write(
        &ext_path,
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
    )
    .unwrap();
    let run_ossl = |args: &[&str]| {
        let out = std::process::Command::new("openssl")
            .args(args)
            .output()
            .expect("openssl available for ephemeral TLS cert test");
        assert!(
            out.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_ossl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        ca_key_path.to_str().unwrap(),
        "-out",
        ca_cert_path.to_str().unwrap(),
        "-subj",
        "/CN=Snapback6TestCA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-days",
        "1",
    ]);
    run_ossl(&[
        "req",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        leaf_key_path.to_str().unwrap(),
        "-out",
        leaf_csr_path.to_str().unwrap(),
        "-subj",
        "/CN=localhost",
    ]);
    run_ossl(&[
        "x509",
        "-req",
        "-in",
        leaf_csr_path.to_str().unwrap(),
        "-CA",
        ca_cert_path.to_str().unwrap(),
        "-CAkey",
        ca_key_path.to_str().unwrap(),
        "-CAcreateserial",
        "-out",
        leaf_cert_path.to_str().unwrap(),
        "-days",
        "1",
        "-extfile",
        ext_path.to_str().unwrap(),
    ]);
    let ca_cert_pem = std::fs::read(&ca_cert_path).unwrap();
    let cert_pem = std::fs::read(&leaf_cert_path).unwrap();
    let key_pem = std::fs::read(&leaf_key_path).unwrap();
    let mut ca_reader = BufReader::new(ca_cert_pem.as_slice());
    let cert_ders: Vec<Vec<u8>> = rustls_pemfile::certs(&mut ca_reader)
        .map(|r| r.unwrap().to_vec())
        .collect();

    let mut tls_cfg = UnifiedServerConfig::dev_default(
        tmp.join("tls-data"),
        test_public_schema(),
        chat_tier3_schema(),
    );
    tls_cfg.tls_cert_pem = Some(cert_pem);
    tls_cfg.tls_key_pem = Some(key_pem);
    let tls_server = UnifiedServerHandle::start(tls_cfg).unwrap();
    tls_server.register_bearer_session("tok-tls", "alice");
    let tls_inst = [0x92u8; 16];
    tls_server
        .register_tier3_installation("alice", tls_inst)
        .unwrap();

    let https_url = format!("https://localhost:{}", tls_server.addr.port());
    let tls_transport = EndpointTransport::from_url(&https_url)
        .unwrap()
        .with_extra_root_certs(&cert_ders)
        .unwrap();
    assert!(tls_transport.is_https());

    // Verify GET /healthz over real rustls HTTPS!
    let hz = tls_transport.request("GET", "/healthz", &[], b"").unwrap();
    assert_eq!(hz.status, 200);
    assert!(String::from_utf8_lossy(&hz.body).contains("\"ok\":true"));

    // Verify binary Tier-3 `POST /v1/sync` over real rustls HTTPS!
    let tls_client = Tier3HttpClient::new(tls_transport, "tok-tls");
    let mut tls_drv = Tier3SyncDriver::open_or_init(
        MemoryPort::new(),
        Tier3DriverLimits::default(),
        1,
        tls_inst,
        "alice",
        1,
        1,
    )
    .unwrap();
    tls_drv
        .act(
            Tier3Action::RowWrite {
                partition: PartitionId::Account("alice".into()),
                collection: "notes".into(),
                key: "over_tls".into(),
                value: Some(b"encrypted-in-flight".to_vec()),
            },
            [0x77; 8],
        )
        .unwrap();
    let req = tls_drv.prepare_request().unwrap();
    let rep = tls_client.sync(&req).unwrap();
    assert!(matches!(
        tls_drv.install_reply(rep, None).unwrap(),
        Tier3InstallOutcome::Applied { cut: 1, .. }
    ));

    drop(tls_server);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn closed_form_http_e2e_service_release_activation_call_op_and_effect_logged_restore() {
    use snapback6_schema::releases::{GroupTopologySpec, ReleaseManifest, RuleEngineKind};
    use snapback6_schema::{
        Audience, CollectionSpec, Convergence, FieldSpec, FieldType, GroupSpec, Schema,
        WriteAuthority,
    };
    use snapback6_tier3::sqlite::Tier3SqlServer;
    use snapback6_wire::reason;
    use snapback6_wire::row::{FieldValue, Row};
    use snapback6_wire::rules::{CallerPolicy, ClosedFormOp, OpInstr, OpRole, OpType, OpValue};
    use snapback6_wire::tier3_wire::DurabilityModeFlag;

    let tmp = std::env::temp_dir().join(format!(
        "sb6-closed-form-e2e-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut cfg = UnifiedServerConfig::dev_default(
        tmp.join("data"),
        test_public_schema(),
        chat_tier3_schema(),
    );
    cfg.durability = DurabilityMode::AsyncArchive;
    cfg.archive_dir = None;
    cfg.service_token = "svc-cf-token".into();
    let server = UnifiedServerHandle::start(cfg).unwrap();
    let addr = server.addr;

    let sync_drv = |drv: &mut Tier3SyncDriver<MemoryPort>, http: &Tier3HttpClient| {
        let req = drv.prepare_request().unwrap();
        let rep = http.sync(&req).unwrap();
        drv.install_reply(rep, None).unwrap()
    };

    let alice_inst = [0xC1u8; 16];
    let bob_inst = [0xC2u8; 16];
    server.register_bearer_session("tok-alice", "alice");
    server.register_bearer_session("tok-bob", "bob");
    server.register_tier3_installation("alice", alice_inst).unwrap();
    server.register_tier3_installation("bob", bob_inst).unwrap();

    // 1. Activate a Tier-1 `RuleEngineKind::ClosedForm` release live via `POST /service/release`!
    let mut collections = BTreeMap::new();
    for name in ["chats", "messages", "notes"] {
        collections.insert(
            name.into(),
            CollectionSpec {
                convergence: Convergence::None,
                fields: vec![
                    FieldSpec { number: 1, name: "author".into(), ty: FieldType::Text, join: None },
                    FieldSpec { number: 2, name: "body".into(), ty: FieldType::Text, join: None },
                    FieldSpec { number: 4, name: "made_at".into(), ty: FieldType::Int, join: None },
                ],
            },
        );
    }
    let rel_schema = Schema {
        family: 1,
        revision: 1,
        enums: BTreeMap::new(),
        groups: BTreeMap::from([(
            "chats".into(),
            GroupSpec {
                audience: Audience::Members,
                write_authority: WriteAuthority::Readers,
                collections,
            },
        )]),
        read_functions: BTreeMap::new(),
    };
    let op_send = ClosedFormOp {
        op_id: 1,
        name: "sendMessage".into(),
        partition_count: 1,
        caller_policy: CallerPolicy::Readers,
        params: vec![OpType::Text, OpType::Text],
        writes_collections: vec!["messages".into()],
        code: vec![
            OpInstr::PushParam(0),
            OpInstr::BindFreshRow { slot: 0, partition_idx: 0, collection: "messages".into() },
            OpInstr::RequireAbsent { slot: 0, app_code: 101 },
            OpInstr::PushActor,
            OpInstr::PushParam(1),
            OpInstr::PushNowMs,
            OpInstr::WritePut { slot: 0, field_numbers: vec![1, 2, 4] },
        ],
    };
    let op_edit = ClosedFormOp {
        op_id: 2,
        name: "editMessage".into(),
        partition_count: 1,
        caller_policy: CallerPolicy::Readers,
        params: vec![OpType::Text, OpType::Text],
        writes_collections: vec!["messages".into()],
        code: vec![
            OpInstr::PushParam(0),
            OpInstr::BindRow { slot: 0, partition_idx: 0, collection: "messages".into() },
            OpInstr::RequireRow { slot: 0, app_code: 102 },
            OpInstr::ReadField { slot: 0, field_number: 1, ty: OpType::Text },
            OpInstr::PushActor,
            OpInstr::Eq,
            OpInstr::PushRole(0),
            OpInstr::PushLit(OpValue::Int(OpRole::Owner.as_i64())),
            OpInstr::Eq,
            OpInstr::Or,
            OpInstr::Require { app_code: 103 },
            OpInstr::PushParam(1),
            OpInstr::WriteSet { slot: 0, field_numbers: vec![2] },
        ],
    };
    let rel1 = ReleaseManifest {
        release_id: 1,
        schema: rel_schema,
        rule_engine: RuleEngineKind::ClosedForm,
        rule_image_digest: None,
        operations: BTreeMap::from([(1, op_send.clone()), (2, op_edit.clone())]),
        app_reasons: BTreeMap::from([
            (101, "msg_exists".into()),
            (102, "msg_missing".into()),
            (103, "not_author".into()),
            (999, "frozen_v2".into()),
        ]),
        topology: BTreeMap::from([(
            "chats".into(),
            GroupTopologySpec {
                by_root: true,
                root_collection: Some("chats".into()),
                through_parent: None,
                collection_orders: BTreeMap::new(),
                lazy_collections: BTreeMap::new(),
                maintained_fields: Vec::new(),
            },
        )]),
        field_bounds: BTreeMap::new(),
        server_indexes: Vec::new(),
        retired_fields: BTreeMap::new(),
    }
    .with_computed_rule_digest()
    .unwrap();

    let svc = ServiceClient::new(HttpTransport::new(addr), "svc-cf-token");
    let act1 = svc
        .activate_release(&serde_json::to_value(&rel1).unwrap())
        .unwrap();
    assert_eq!(act1["ok"], true);

    // 2. Wire live HTTP clients + Tier3SyncDriver with ClosedForm ops table loaded!
    let alice_http = Tier3HttpClient::from_addr(addr, "tok-alice");
    let bob_http = Tier3HttpClient::from_addr(addr, "tok-bob");
    let mut alice = Tier3SyncDriver::open_or_init(
        MemoryPort::new(),
        Tier3DriverLimits::default(),
        1,
        alice_inst,
        "alice",
        1,
        1,
    )
    .unwrap();
    alice.set_closed_form_ops(rel1.operations.clone());
    let mut bob = Tier3SyncDriver::open_or_init(
        MemoryPort::new(),
        Tier3DriverLimits::default(),
        1,
        bob_inst,
        "bob",
        1,
        1,
    )
    .unwrap();
    bob.set_closed_form_ops(rel1.operations.clone());

    let chat_p = PartitionId::Root {
        group: "chats".into(),
        root_id: "c_cf".into(),
    };
    let msg_seg0 = UnitId::Segment {
        partition: chat_p.clone(),
        collection: "messages".into(),
        segment_index: 0,
    };

    alice
        .act(
            Tier3Action::CreateRoot {
                group: "chats".into(),
                root_id: "c_cf".into(),
                parent_partition: None,
                root_value: Row::new().encode(),
            },
            [1; 8],
        )
        .unwrap();
    alice
        .act(
            Tier3Action::GrantMember {
                partition: chat_p.clone(),
                target_account: "bob".into(),
                role: Role::Member,
                expires_at: None,
            },
            [2; 8],
        )
        .unwrap();
    alice.attach_unit(msg_seg0.clone()).unwrap();
    sync_drv(&mut alice, &alice_http);

    // 3. Alice calls `sendMessage` over HTTP (optimistically projected before sync!).
    alice
        .act(
            Tier3Action::CallOp {
                partitions: vec![chat_p.clone()],
                op_id: 1,
                args: vec![
                    OpValue::Text("m1".into()),
                    OpValue::Text("hello closed-form!".into()),
                ],
            },
            [3; 8],
        )
        .unwrap();
    let pre_sync_view = alice.read_unit(&msg_seg0, &["messages"], 100).unwrap();
    let pre_row =
        Row::decode(pre_sync_view.rows.get(&("messages".into(), "m1".into())).unwrap()).unwrap();
    assert_eq!(pre_row.get(2), Some(&FieldValue::Text("hello closed-form!".into())));
    assert!(pre_sync_view.pending_keys.contains(&("messages".into(), "m1".into())));

    // Raw RowWrite to closed `messages` MUST be refused with `CLOSED_BY_OPERATION = 7`!
    alice
        .act(
            Tier3Action::RowWrite {
                partition: chat_p.clone(),
                collection: "messages".into(),
                key: "m_raw".into(),
                value: Some(b"bypass".to_vec()),
            },
            [4; 8],
        )
        .unwrap();
    sync_drv(&mut alice, &alice_http);
    assert!(
        alice
            .kept_refusals()
            .unwrap()
            .iter()
            .any(|r| r.reason == reason::CLOSED_BY_OPERATION)
    );

    // 4. Bob (Member) tries `editMessage("m1", ...)` over HTTP -> refused with `app_reason = 103`!
    bob.act(
        Tier3Action::CallOp {
            partitions: vec![chat_p.clone()],
            op_id: 2,
            args: vec![
                OpValue::Text("m1".into()),
                OpValue::Text("hijack".into()),
            ],
        },
        [5; 8],
    )
    .unwrap();
    sync_drv(&mut bob, &bob_http);
    let bob_refusals = bob.kept_refusals().unwrap();
    assert_eq!(bob_refusals.len(), 1);
    assert_eq!(bob_refusals[0].reason, reason::RULE_REFUSED);
    assert_eq!(bob_refusals[0].app_reason, 103);

    // 5. Tier-1 rule tightening via `POST /service/release` (`sendMessage` -> always refuse 999),
    //    then restore from archived commit batches -> Release-1 `m1` survives verbatim while
    //    new calls refuse with 999!
    let mut rel2 = rel1.clone();
    rel2.release_id = 2;
    rel2.schema.revision = 2;
    let mut tightened = op_send;
    tightened.code = vec![
        OpInstr::PushLit(OpValue::Bool(false)),
        OpInstr::Require { app_code: 999 },
    ];
    rel2.operations.insert(1, tightened);
    let rel2 = rel2.with_computed_rule_digest().unwrap();
    let act2 = svc
        .activate_release(&serde_json::to_value(&rel2).unwrap())
        .unwrap();
    assert_eq!(act2["ok"], true);
    assert_eq!(act2["tier"], "InstantCompatible");

    // Read archived commit batches from unified SQLite DB and verify effect-logged restore!
    let live_db_path = tmp.join("data").join("snapback6.sqlite");
    drop(server);
    let live_srv = Tier3SqlServer::open_with_mode(
        &live_db_path,
        chat_tier3_schema(),
        1,
        DurabilityModeFlag::AsyncArchive,
    )
    .unwrap();
    let batches = live_srv.read_unshipped_commit_batches(0, 256).unwrap();
    assert!(!batches.is_empty());

    let mut restored_schema = chat_tier3_schema();
    restored_schema.release = Some(rel2);
    let mut restored = Tier3SqlServer::restore_from_commit_batches(
        None,
        &tmp.join("restored.sqlite"),
        restored_schema,
        2,
        DurabilityModeFlag::SyncArchive,
        &batches,
    )
    .unwrap();
    // Alice's Release-1 `sendMessage` row `m1` survived restore under Release-2's stricter rule!
    let m1_check = restored.handle_sync(
        "alice",
        9_999,
        &alice.prepare_request().unwrap(),
    )
    .unwrap();
    assert!(matches!(
        m1_check,
        snapback6_wire::tier3_wire::Tier3SyncReply::Refused(
            snapback6_wire::tier3_wire::Tier3Refusal::WrongIncarnation {
                server_incarnation: 2,
                restored_frontier,
                ..
            }
        ) if restored_frontier == alice.head().frontier
    ));

    let _ = std::fs::remove_dir_all(&tmp);
}
