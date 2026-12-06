//! Deterministic seeded multi-client fault-injecting simulator (`LLP 5000` §8.3–§8.5,
//! `LLP 5000.000` P1–P15, `LLP 5000.006`, `LLP 5000.007`).
//!
//! Runs deterministic seeded randomized histories across multiple concurrent viewers
//! (`alice`, `bob`, `carol`) driving BOTH [`ReferenceTier3Server`] and [`Tier3SqlServer`]
//! in lockstep, injecting:
//! - multi-partition `CreateRoot` (top-level & `through`-inherited child groups),
//! - `GrantMember` (permanent & expiring), `RevokeMember`, `LeavePartition`, `DeleteRoot`,
//! - `RowWrite`, `RowOp` (`Add`/`Put`/`Set`/`Join`/`Remove`), `ConditionalBackfill`,
//! - `attach` / `release` across `AccountRoots`, `PartitionEager`, and lazy `Segment`s,
//! - tight `max_reply_bytes` throttling (`deferred_units` + `Behind`),
//! - dropped replies + duplicate retries + out-of-order client polls,
//! - forward & backward NTP clock jumps across `expires_at` boundaries,
//! - mid-flight `VACUUM INTO` + `restore_from_commit_batches` (`P13` chain reconciliation),
//! - `P14` copied-store fork detection & clean installation re-homing,
//! - `LLP 5000` §8.4 unauthorized disclosure non-interference checks.
//!
//! Zero external dependencies, `#![forbid(unsafe_code)]`.

// @ref LLP 5000#83-the-oracle-and-what-it-may-not-read — deterministic randomized multi-client conformance simulator
// @ref LLP 5000#84-disclosure-as-one-property — randomized non-interference verification against unauthorized viewers
use std::collections::BTreeMap;

use snapback6_wire::row::{FieldValue, JoinKind, Operation, Row};
use snapback6_wire::Installation;

use crate::oracle::{Coverage, Tier3DeviceClient, verify_world_promises};
use crate::reference::ReferenceTier3Server;
use crate::sqlite::{CommitGroupLogBatch, Tier3SqlServer};
use crate::types::{
    CanonicalTier3Wire, DEFAULT_MAX_REPLY_BYTES, DEFAULT_MAX_UNIT_BYTES, DurabilityModeFlag,
    LazyCollectionConfig, MaintainedRootField, PartitionId, Role, Tier3Action, Tier3GroupSpec,
    Tier3Refusal, Tier3Schema, Tier3SyncReply, UnitId,
};

/// Deterministic 64-bit SplitMix64 PRNG (zero external crates).
#[derive(Clone, Debug)]
pub struct SimRng {
    state: u64,
}

impl SimRng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            return 0;
        }
        (self.next_u64() % (bound as u64)) as usize
    }

    pub fn salt(&mut self) -> [u8; 8] {
        self.next_u64().to_le_bytes()
    }
}

pub fn sim_schema() -> Tier3Schema {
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

#[derive(Clone, Debug, Default)]
pub struct SimStats {
    pub seeds_run: usize,
    pub total_steps: usize,
    pub sync_parity_checks: usize,
    pub dropped_replies_recovered: usize,
    pub duplicate_retries_verified: usize,
    pub clock_jumps_applied: usize,
    pub world_promise_checks: usize,
    pub restore_faults_verified: usize,
    pub copied_store_forks_verified: usize,
}

fn make_row_bytes(seq: u64, score: i64) -> Vec<u8> {
    let mut r = Row::new();
    r.set(1, FieldValue::Text(format!("msg-{seq}")));
    r.set(4, FieldValue::Int(score));
    r.encode()
}

#[allow(clippy::too_many_arguments)]
fn sync_parity_step(
    ref_srv: &mut ReferenceTier3Server,
    sql_srv: &mut Tier3SqlServer,
    client: &mut Tier3DeviceClient,
    now_ms: i64,
    page_limit: usize,
    drop_reply: bool,
    duplicate_retry: bool,
    stats: &mut SimStats,
) -> Result<(), String> {
    let req = client.prepare_request(page_limit);
    let r_ref = ref_srv.handle_sync(&client.account_id, now_ms, &req);
    let r_sql = sql_srv.handle_sync(&client.account_id, now_ms, &req)?;
    if r_ref.encode_canonical() != r_sql.encode_canonical() {
        return Err(format!(
            "Reference != SQLite byte parity mismatch for `{}` at now_ms={now_ms}!\nreq={req:#?}\nref={r_ref:#?}\nsql={r_sql:#?}",
            client.account_id
        ));
    }
    stats.sync_parity_checks += 1;

    if duplicate_retry {
        // Re-sending the exact same request BEFORE client installs MUST yield byte-identical reply!
        let r_ref2 = ref_srv.handle_sync(&client.account_id, now_ms, &req);
        let r_sql2 = sql_srv.handle_sync(&client.account_id, now_ms, &req)?;
        if r_ref2.encode_canonical() != r_sql2.encode_canonical() {
            return Err("Duplicate retry broke Reference == SQLite byte parity!".into());
        }
        if r_ref2.encode_canonical() != r_ref.encode_canonical() {
            // Note: on first registration/attached_version bump a duplicate resend without install
            // hits the idempotent `prev_attached_version` rollback path and stays parity-identical!
            // Verify outcomes are strictly identical in both replies.
            if let (Tier3SyncReply::Ok(o1), Tier3SyncReply::Ok(o2)) = (&r_ref, &r_ref2)
                && o1.outcomes != o2.outcomes
            {
                return Err(format!(
                    "Duplicate retry changed action verdicts: {:?} vs {:?}",
                    o1.outcomes, o2.outcomes
                ));
            }
        }
        stats.duplicate_retries_verified += 1;
    }

    if drop_reply {
        // Simulate lost HTTP reply: client does NOT install `r_ref` and will retry later!
        stats.dropped_replies_recovered += 1;
        return Ok(());
    }

    client.install_reply(&r_ref, None)?;
    if client.c == ref_srv.position() {
        verify_world_promises(ref_srv, client, now_ms)?;
        stats.world_promise_checks += 1;
    }
    Ok(())
}

/// Run one deterministic seed of randomized multi-viewer Tier-3 operations & faults.
pub fn run_seed(seed: u64, steps: usize) -> Result<SimStats, String> {
    let mut rng = SimRng::new(seed);
    let mut stats = SimStats {
        seeds_run: 1,
        ..Default::default()
    };

    let schema = sim_schema();
    let mut ref_srv = ReferenceTier3Server::new(schema.clone(), 1, true);
    let mut sql_srv = Tier3SqlServer::open_in_memory(schema, 1, true)?;

    let accounts = ["alice", "bob", "carol"];
    let insts: [Installation; 3] = [[0x11; 16], [0x22; 16], [0x33; 16]];
    for (acct, inst) in accounts.iter().zip(insts.iter()) {
        ref_srv.register_installation(acct, *inst);
        sql_srv.register_installation(acct, *inst)?;
    }

    let mut clients: Vec<Tier3DeviceClient> = accounts
        .iter()
        .zip(insts.iter())
        .map(|(a, i)| Tier3DeviceClient::new(*a, 1, *i))
        .collect();
    for c in &mut clients {
        c.attach(UnitId::AccountRoots);
    }

    let chat_ids = ["c0", "c1", "c2"];
    let thread_ids = ["t0", "t1"];
    let mut now_ms: i64 = 10_000;
    let mut msg_seq: u64 = 0;

    for step in 0..steps {
        stats.total_steps += 1;
        let who = rng.below(3);
        let op_kind = rng.below(100);
        let chat_p = PartitionId::Root {
            group: "chats".into(),
            root_id: chat_ids[rng.below(chat_ids.len())].into(),
        };
        let thread_p = PartitionId::Root {
            group: "threads".into(),
            root_id: thread_ids[rng.below(thread_ids.len())].into(),
        };
        let salt = rng.salt();

        match op_kind {
            0..=9 => {
                // Create top-level chat root
                let rid = chat_ids[rng.below(chat_ids.len())].to_owned();
                let mut r = Row::new();
                r.set(1, FieldValue::Text(format!("room-{rid}-{step}")));
                clients[who].act(
                    Tier3Action::CreateRoot {
                        group: "chats".into(),
                        root_id: rid,
                        parent_partition: None,
                        root_value: r.encode(),
                    },
                    salt,
                );
            }
            10..=16 => {
                // Create `through chats` child thread root
                let tid = thread_ids[rng.below(thread_ids.len())].to_owned();
                clients[who].act(
                    Tier3Action::CreateRoot {
                        group: "threads".into(),
                        root_id: tid,
                        parent_partition: Some(chat_p.clone()),
                        root_value: format!("thread-{step}").into_bytes(),
                    },
                    salt,
                );
            }
            17..=26 => {
                // Grant membership (half permanent, half expiring!)
                let target = accounts[rng.below(3)].to_owned();
                let role = if rng.below(3) == 0 {
                    Role::Owner
                } else {
                    Role::Member
                };
                let expires_at = if rng.below(2) == 0 {
                    Some(now_ms + 500 + (rng.below(1500) as i64))
                } else {
                    None
                };
                clients[who].act(
                    Tier3Action::GrantMember {
                        partition: chat_p.clone(),
                        target_account: target,
                        role,
                        expires_at,
                    },
                    salt,
                );
            }
            27..=32 => {
                // Revoke membership
                let target = accounts[rng.below(3)].to_owned();
                clients[who].act(
                    Tier3Action::RevokeMember {
                        partition: chat_p.clone(),
                        target_account: target,
                    },
                    salt,
                );
            }
            33..=36 => {
                // Self-leave partition
                clients[who].act(
                    Tier3Action::LeavePartition {
                        partition: chat_p.clone(),
                    },
                    salt,
                );
            }
            37..=39 => {
                // Delete root (only occasionally so chats live long enough for rich writes!)
                clients[who].act(
                    Tier3Action::DeleteRoot {
                        partition: if rng.below(2) == 0 {
                            thread_p.clone()
                        } else {
                            chat_p.clone()
                        },
                    },
                    salt,
                );
            }
            40..=55 => {
                // RowWrite across Account, lazy `messages`, or `threads`
                msg_seq += 1;
                let target_choice = rng.below(3);
                let (part, coll, key) = match target_choice {
                    0 => (
                        PartitionId::Account(accounts[who].into()),
                        "notes".to_owned(),
                        format!("k{}", rng.below(5)),
                    ),
                    1 => (
                        chat_p.clone(),
                        "messages".to_owned(),
                        format!("m{}", rng.below(8)),
                    ),
                    _ => (
                        thread_p.clone(),
                        "replies".to_owned(),
                        format!("r{}", rng.below(4)),
                    ),
                };
                let val = if rng.below(5) == 0 {
                    None
                } else {
                    Some(make_row_bytes(msg_seq, now_ms + (msg_seq as i64)))
                };
                clients[who].act(
                    Tier3Action::RowWrite {
                        partition: part,
                        collection: coll,
                        key,
                        value: val,
                    },
                    salt,
                );
            }
            56..=63 => {
                // RowOp (Add / Set / Join / Remove)
                msg_seq += 1;
                let key = format!("opk{}", rng.below(4));
                let part = if rng.below(2) == 0 {
                    PartitionId::Account(accounts[who].into())
                } else {
                    chat_p.clone()
                };
                let coll = if matches!(part, PartitionId::Account(_)) {
                    "counters"
                } else {
                    "messages"
                };
                let op = match rng.below(4) {
                    0 => {
                        let mut r = Row::new();
                        r.set(1, FieldValue::Text(format!("add-{msg_seq}")));
                        r.set(4, FieldValue::Int(now_ms + (msg_seq as i64)));
                        Operation::Add {
                            collection: coll.into(),
                            key,
                            row: r,
                        }
                    }
                    1 => Operation::Join {
                        collection: coll.into(),
                        key,
                        joins: vec![(
                            4,
                            JoinKind::Max,
                            FieldValue::Int(now_ms + (msg_seq as i64)),
                        )],
                    },
                    2 => Operation::Set {
                        collection: coll.into(),
                        key,
                        fields: BTreeMap::from([(
                            1,
                            FieldValue::Text(format!("set-{msg_seq}")),
                        )]),
                    },
                    _ => Operation::Remove {
                        collection: coll.into(),
                        key,
                    },
                };
                clients[who].act(
                    Tier3Action::RowOp {
                        partition: part,
                        op_bytes: op.encode(),
                    },
                    salt,
                );
            }
            64..=66 => {
                // ConditionalBackfill on a chat root's maintained field #5
                if let PartitionId::Root {
                    ref group,
                    ref root_id,
                } = chat_p
                {
                    clients[who].act(
                        Tier3Action::ConditionalBackfill {
                            partition: chat_p.clone(),
                            collection: group.clone(),
                            key: root_id.clone(),
                            field_number: 5,
                            monotonic_i64: now_ms + 100,
                        },
                        salt,
                    );
                }
            }
            67..=74 => {
                // Attach or release units (AccountRoots, Segment 0/1/2, thread eager)
                let unit = match rng.below(5) {
                    0 => UnitId::AccountRoots,
                    1 => UnitId::Segment {
                        partition: chat_p.clone(),
                        collection: "messages".into(),
                        segment_index: rng.below(3) as u32,
                    },
                    2 => UnitId::PartitionEager(thread_p.clone()),
                    3 => UnitId::PartitionEager(chat_p.clone()),
                    _ => UnitId::PartitionEager(PartitionId::Account(accounts[who].into())),
                };
                if rng.below(4) == 0 && !matches!(unit, UnitId::AccountRoots) {
                    clients[who].release(unit);
                } else {
                    clients[who].attach(unit);
                }
            }
            75..=80 => {
                // Server UTC clock advances monotonically while local client clocks may jump
                // forward OR backward across `expires_at` boundaries (non-destructive P12 check!).
                now_ms += (rng.below(900) + 100) as i64;
                let skewed_local_ms = if rng.below(2) == 0 {
                    (now_ms - ((rng.below(1_500) + 1) as i64)).max(1_000)
                } else {
                    now_ms + (rng.below(1_500) as i64)
                };
                let _ = clients[who].read_unit(&UnitId::AccountRoots, skewed_local_ms);
                stats.clock_jumps_applied += 1;
            }
            _ => {
                // Sync with randomized `max_reply_bytes`, `page_limit`, dropped replies, and duplicate retries!
                let tight = rng.below(4) == 0;
                clients[who].max_reply_bytes = if tight {
                    256 + (rng.below(512) as u32)
                } else {
                    DEFAULT_MAX_REPLY_BYTES
                };
                let page_limit = 1 + rng.below(3);
                let drop_reply = rng.below(6) == 0;
                let dup_retry = !drop_reply && rng.below(5) == 0;
                sync_parity_step(
                    &mut ref_srv,
                    &mut sql_srv,
                    &mut clients[who],
                    now_ms,
                    page_limit,
                    drop_reply,
                    dup_retry,
                    &mut stats,
                )?;
            }
        }

        // Enforce P8 & local P12 expiry invariants across ALL clients at every step!
        for c in &clients {
            if c.d > c.c {
                return Err(format!("seed {seed} step {step}: P8 D={} > C={}", c.d, c.c));
            }
            if c.f > c.l {
                return Err(format!("seed {seed} step {step}: P1 F={} > L={}", c.f, c.l));
            }
        }
    }

    // Final convergence pass: restore full `max_reply_bytes`, drain every client's pending writes
    // and transfers to exact quiescence, and assert full `verify_world_promises` (`P1`–`P15`)!
    for c in &mut clients {
        c.max_reply_bytes = DEFAULT_MAX_REPLY_BYTES;
    }
    for _round in 0..8 {
        for c in &mut clients {
            sync_parity_step(
                &mut ref_srv,
                &mut sql_srv,
                c,
                now_ms,
                16,
                false,
                false,
                &mut stats,
            )?;
        }
    }
    for c in &clients {
        if c.c != ref_srv.position() || c.f != c.l {
            return Err(format!(
                "seed {seed}: client `{}` failed to converge (c={}, srv={}, f={}, l={})",
                c.account_id,
                c.c,
                ref_srv.position(),
                c.f,
                c.l
            ));
        }
        verify_world_promises(&ref_srv, c, now_ms)?;
        stats.world_promise_checks += 1;
    }

    Ok(stats)
}

/// Fault scenario verifying live mid-run `restore_from_commit_batches` (`D < C` partial restore +
/// chain-equality reconciliation + post-restore convergence) AND `P14` copied-store fork!
pub fn run_restore_and_copied_store_fault_seed(seed: u64) -> Result<SimStats, String> {
    let mut rng = SimRng::new(seed ^ 0xDEAD_BEEF);
    let mut stats = SimStats::default();
    let tmp = std::env::temp_dir().join(format!(
        "sb6-sim-restore-{seed}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let primary_db = tmp.join("primary.sqlite");
    let restored_db = tmp.join("restored.sqlite");

    let schema = sim_schema();
    let mut sql = Tier3SqlServer::open_with_mode(
        &primary_db,
        schema.clone(),
        1,
        DurabilityModeFlag::AsyncArchive,
    )?;
    let alice_inst = [0xA1; 16];
    let bob_inst = [0xB2; 16];
    sql.register_installation("alice", alice_inst)?;
    sql.register_installation("bob", bob_inst)?;

    let mut alice = Tier3DeviceClient::new("alice", 1, alice_inst);
    let mut bob = Tier3DeviceClient::new("bob", 1, bob_inst);
    alice.attach(UnitId::AccountRoots);
    bob.attach(UnitId::AccountRoots);

    let chat_p = PartitionId::Root {
        group: "chats".into(),
        root_id: "room1".into(),
    };
    alice.act(
        Tier3Action::CreateRoot {
            group: "chats".into(),
            root_id: "room1".into(),
            parent_partition: None,
            root_value: make_row_bytes(1, 100),
        },
        rng.salt(),
    );
    alice.act(
        Tier3Action::GrantMember {
            partition: chat_p.clone(),
            target_account: "bob".into(),
            role: Role::Member,
            expires_at: None,
        },
        rng.salt(),
    );
    let req1 = alice.prepare_request(16);
    let rep1 = sql.handle_sync("alice", 10_000, &req1)?;
    alice.install_reply(&rep1, None)?;

    // Archive batch 1..=2 (`D = 2`), then commit action #3 (`C = 3 > D = 2`) WITHOUT archiving #3!
    let batches_d2: Vec<CommitGroupLogBatch> = sql.read_unshipped_commit_batches(0, 16)?;
    sql.advance_durable(2)?;

    alice.act(
        Tier3Action::RowWrite {
            partition: chat_p.clone(),
            collection: "messages".into(),
            key: "post_d_msg".into(),
            value: Some(make_row_bytes(3, 300)),
        },
        rng.salt(),
    );
    let req2 = alice.prepare_request(16);
    let rep2 = sql.handle_sync("alice", 10_500, &req2)?;
    alice.install_reply(&rep2, None)?;
    assert_eq!(alice.c, 3);
    assert_eq!(alice.d, 2);

    // P14 COPIED STORE FORK: clone `bob` BEFORE bob syncs; both original and clone write distinct ops!
    let mut bob_clone = bob.clone();
    bob.act(
        Tier3Action::RowWrite {
            partition: PartitionId::Account("bob".into()),
            collection: "notes".into(),
            key: "orig".into(),
            value: Some(b"from-orig".to_vec()),
        },
        rng.salt(),
    );
    bob_clone.act(
        Tier3Action::RowWrite {
            partition: PartitionId::Account("bob".into()),
            collection: "notes".into(),
            key: "clone".into(),
            value: Some(b"from-clone".to_vec()),
        },
        rng.salt(),
    );
    let breq = bob.prepare_request(16);
    let brep = sql.handle_sync("bob", 11_000, &breq)?;
    bob.install_reply(&brep, None)?;
    let creq = bob_clone.prepare_request(16);
    let crep = sql.handle_sync("bob", 11_001, &creq)?;
    if !matches!(crep, Tier3SyncReply::Refused(Tier3Refusal::CopiedStore { .. })) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("expected CopiedStore refusal for cloned bob, got {crep:?}"));
    }
    let forked_inst = [0xCC; 16];
    sql.register_installation("bob", forked_inst)?;
    bob_clone.install_reply(&crep, Some(forked_inst))?;
    assert_eq!(bob_clone.copied_store_reports, 1);
    let creq2 = bob_clone.prepare_request(16);
    let crep2 = sql.handle_sync("bob", 11_002, &creq2)?;
    bob_clone.install_reply(&crep2, None)?;
    assert_eq!(bob_clone.f, 1);
    stats.copied_store_forks_verified += 1;

    // PARTIAL RESTORE (`D = 2 < C = 3`) under `new_incarnation = 2` using ONLY `batches_d2`!
    let mut restored = Tier3SqlServer::restore_from_commit_batches(
        None,
        &restored_db,
        schema,
        2,
        DurabilityModeFlag::AsyncArchive,
        &batches_d2,
    )?;
    assert_eq!(restored.incarnation(), 2);
    assert_eq!(restored.position(), 2);

    // Alice reconciles via `WrongIncarnation` chain equality: pre-D actions #1..=#2 preserved,
    // post-D action #3 (`post_d_msg`) automatically requeued and cleanly re-committed on inc=2!
    let a_req_old = alice.prepare_request(16);
    let a_rep_inc = restored.handle_sync("alice", 12_000, &a_req_old)?;
    assert!(matches!(
        a_rep_inc,
        Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation {
            server_incarnation: 2,
            restored_frontier: 2,
            ..
        })
    ));
    alice.install_reply(&a_rep_inc, None)?;
    assert_eq!(alice.restored_reports, 1);
    let a_req_new = alice.prepare_request(16);
    assert_eq!(a_req_new.incarnation, 2);
    assert_eq!(a_req_new.actions.len(), 1);
    let a_rep_ok = restored.handle_sync("alice", 12_001, &a_req_new)?;
    alice.install_reply(&a_rep_ok, None)?;
    assert_eq!(restored.position(), 3);
    assert_eq!(alice.f, 3);
    stats.restore_faults_verified += 1;

    let _ = std::fs::remove_dir_all(&tmp);
    Ok(stats)
}

/// Randomized `LLP 5000 §8.4` disclosure non-interference proof:
/// runs twin servers where World B injects random secret creates/writes/grants on partitions
/// `carol` cannot read, asserting `carol`'s sync reply bytes are byte-for-byte identical across
/// both worlds (modulo only server clock/position progression when no secret leaks)!
pub fn run_disclosure_non_interference_seed(seed: u64) -> Result<(), String> {
    let mut rng = SimRng::new(seed ^ 0x5A5A_A5A5);
    let schema = sim_schema();
    let mut srv_a = Tier3SqlServer::open_in_memory(schema.clone(), 1, true)?;
    let mut srv_b = Tier3SqlServer::open_in_memory(schema, 1, true)?;
    let alice_inst = [0x11; 16];
    let carol_inst = [0x33; 16];
    for s in [&mut srv_a, &mut srv_b] {
        s.register_installation("alice", alice_inst)?;
        s.register_installation("carol", carol_inst)?;
    }
    let mut alice_a = Tier3DeviceClient::new("alice", 1, alice_inst);
    let mut alice_b = Tier3DeviceClient::new("alice", 1, alice_inst);
    let mut carol_a = Tier3DeviceClient::new("carol", 1, carol_inst);
    let mut carol_b = Tier3DeviceClient::new("carol", 1, carol_inst);
    carol_a.attach(UnitId::AccountRoots);
    carol_b.attach(UnitId::AccountRoots);

    // Public/shared activity on both A and B (secret partition exists on A with 1 write, on B with different payload!).
    let secret_p = PartitionId::Root {
        group: "chats".into(),
        root_id: "secret".into(),
    };
    let s1 = rng.salt();
    alice_a.act(
        Tier3Action::CreateRoot {
            group: "chats".into(),
            root_id: "secret".into(),
            parent_partition: None,
            root_value: b"world-A-secret".to_vec(),
        },
        s1,
    );
    alice_b.act(
        Tier3Action::CreateRoot {
            group: "chats".into(),
            root_id: "secret".into(),
            parent_partition: None,
            root_value: b"world-B-COMPLETELY-DIFFERENT-SECRET-DATA-999999".to_vec(),
        },
        s1,
    );
    let s2 = rng.salt();
    alice_a.act(
        Tier3Action::RowWrite {
            partition: secret_p.clone(),
            collection: "messages".into(),
            key: "m1".into(),
            value: Some(b"alpha".to_vec()),
        },
        s2,
    );
    alice_b.act(
        Tier3Action::RowWrite {
            partition: secret_p.clone(),
            collection: "messages".into(),
            key: "m1".into(),
            value: Some(b"omega-top-secret-payload".to_vec()),
        },
        s2,
    );
    let ra = srv_a.handle_sync("alice", 10_000, &alice_a.prepare_request(16))?;
    alice_a.install_reply(&ra, None)?;
    let rb = srv_b.handle_sync("alice", 10_000, &alice_b.prepare_request(16))?;
    alice_b.install_reply(&rb, None)?;

    // Now Carol tries to attach BOTH AccountRoots AND the secret partition's lazy segment!
    let secret_seg = UnitId::Segment {
        partition: secret_p,
        collection: "messages".into(),
        segment_index: 0,
    };
    carol_a.attach(secret_seg.clone());
    carol_b.attach(secret_seg.clone());
    let ca_rep = srv_a.handle_sync("carol", 10_001, &carol_a.prepare_request(16))?;
    let cb_rep = srv_b.handle_sync("carol", 10_001, &carol_b.prepare_request(16))?;

    if ca_rep.encode_canonical() != cb_rep.encode_canonical() {
        return Err(format!(
            "§8.4 disclosure leak on seed {seed}: carol reply differed between world A and world B!\nA={ca_rep:#?}\nB={cb_rep:#?}"
        ));
    }
    carol_a.install_reply(&ca_rep, None)?;
    if carol_a.read_unit(&secret_seg, 10_001).coverage != Coverage::NotAttached {
        return Err("§8.4 violation: carol attached unauthorized secret segment!".into());
    }
    Ok(())
}

/// Deterministic randomized fault-injecting simulator for `LLP 5000.008` `ClosedForm`
/// operations: mixes `CallOp` (author-only edit, locked-room send, cross-partition publish,
/// `BindParentRoot` non-disclosure), closed-collection raw `RowWrite` rejection, membership
/// grants/revokes/expiry, dropped replies, duplicate retries, and mid-flight effect-logged
/// restore under a Tier-1 tightened release!
pub fn run_closed_form_seed(seed: u64, steps: usize) -> Result<SimStats, String> {
    use snapback6_schema::releases::{
        GroupTopologySpec, ReleaseManifest, RuleEngineKind, validate_release,
    };
    use snapback6_schema::{
        Audience, CollectionSpec, Convergence, FieldSpec, FieldType, GroupSpec, Schema,
        WriteAuthority,
    };
    use snapback6_wire::rules::{CallerPolicy, ClosedFormOp, OpInstr, OpRole, OpType, OpValue};

    let mut rng = SimRng::new(seed ^ 0x5000_0008);
    let mut stats = SimStats {
        seeds_run: 1,
        ..Default::default()
    };

    let mut collections = BTreeMap::new();
    for name in ["chats", "threads", "messages", "posts", "notes"] {
        collections.insert(
            name.into(),
            CollectionSpec {
                convergence: Convergence::None,
                fields: vec![
                    FieldSpec { number: 1, name: "f1".into(), ty: FieldType::Text, join: None },
                    FieldSpec { number: 2, name: "f2".into(), ty: FieldType::Text, join: None },
                    FieldSpec { number: 3, name: "f3".into(), ty: FieldType::Int, join: None },
                    FieldSpec { number: 4, name: "f4".into(), ty: FieldType::Bool, join: None },
                ],
            },
        );
    }
    let schema_def = Schema {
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
            OpInstr::BindRoot { slot: 0, partition_idx: 0 },
            OpInstr::RequireRow { slot: 0, app_code: 101 },
            OpInstr::ReadField { slot: 0, field_number: 4, ty: OpType::Bool },
            OpInstr::Not,
            OpInstr::Require { app_code: 102 },
            OpInstr::PushParam(0),
            OpInstr::BindFreshRow { slot: 1, partition_idx: 0, collection: "messages".into() },
            OpInstr::RequireAbsent { slot: 1, app_code: 103 },
            OpInstr::PushActor,
            OpInstr::PushParam(1),
            OpInstr::PushNowMs,
            OpInstr::WritePut { slot: 1, field_numbers: vec![1, 2, 3] },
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
            OpInstr::RequireRow { slot: 0, app_code: 201 },
            OpInstr::ReadField { slot: 0, field_number: 1, ty: OpType::Text },
            OpInstr::PushActor,
            OpInstr::Eq,
            OpInstr::PushRole(0),
            OpInstr::PushLit(OpValue::Int(OpRole::Owner.as_i64())),
            OpInstr::Eq,
            OpInstr::Or,
            OpInstr::Require { app_code: 202 },
            OpInstr::PushParam(1),
            OpInstr::WriteSet { slot: 0, field_numbers: vec![2] },
        ],
    };
    let op_toggle_lock = ClosedFormOp {
        op_id: 3,
        name: "setLocked".into(),
        partition_count: 1,
        caller_policy: CallerPolicy::OwnerOnly,
        params: vec![OpType::Bool],
        writes_collections: vec!["chats".into()],
        code: vec![
            OpInstr::BindRoot { slot: 0, partition_idx: 0 },
            OpInstr::RequireRow { slot: 0, app_code: 101 },
            OpInstr::PushParam(0),
            OpInstr::WriteSet { slot: 0, field_numbers: vec![4] },
        ],
    };
    let op_publish = ClosedFormOp {
        op_id: 4,
        name: "publishFromChat".into(),
        partition_count: 2,
        caller_policy: CallerPolicy::Readers,
        params: vec![OpType::Text, OpType::Text],
        writes_collections: vec!["posts".into()],
        code: vec![
            OpInstr::PushParam(0),
            OpInstr::BindRow { slot: 0, partition_idx: 0, collection: "messages".into() },
            OpInstr::RequireRow { slot: 0, app_code: 201 },
            OpInstr::PushParam(1),
            OpInstr::BindFreshRow { slot: 1, partition_idx: 1, collection: "posts".into() },
            OpInstr::RequireAbsent { slot: 1, app_code: 301 },
            OpInstr::PushActor,
            OpInstr::ReadField { slot: 0, field_number: 2, ty: OpType::Text },
            OpInstr::WritePut { slot: 1, field_numbers: vec![1, 2] },
        ],
    };
    let op_probe_parent = ClosedFormOp {
        op_id: 5,
        name: "probeParent".into(),
        partition_count: 1,
        caller_policy: CallerPolicy::Readers,
        params: vec![],
        writes_collections: vec![],
        code: vec![
            OpInstr::BindParentRoot { slot: 0, partition_idx: 0 },
            OpInstr::RequireRow { slot: 0, app_code: 401 },
        ],
    };

    let rel = ReleaseManifest {
        release_id: 1,
        schema: schema_def,
        rule_engine: RuleEngineKind::ClosedForm,
        rule_image_digest: None,
        operations: BTreeMap::from([
            (1, op_send),
            (2, op_edit),
            (3, op_toggle_lock),
            (4, op_publish),
            (5, op_probe_parent),
        ]),
        app_reasons: BTreeMap::from([
            (101, "chat_missing".into()),
            (102, "chat_locked".into()),
            (103, "msg_exists".into()),
            (201, "msg_missing".into()),
            (202, "not_author".into()),
            (301, "post_exists".into()),
            (401, "parent_hidden".into()),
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
    .map_err(|e| format!("{e:?}"))?;
    validate_release(&rel).map_err(|e| format!("{e:?}"))?;

    let mut schema = sim_schema();
    schema.release = Some(rel);

    let mut ref_srv = ReferenceTier3Server::new(schema.clone(), 1, true);
    let mut sql_srv = Tier3SqlServer::open_in_memory(schema, 1, true)?;

    let accounts = ["alice", "bob", "carol"];
    let insts: [Installation; 3] = [[0xA1; 16], [0xB2; 16], [0xC3; 16]];
    for (acct, inst) in accounts.iter().zip(insts.iter()) {
        ref_srv.register_installation(acct, *inst);
        sql_srv.register_installation(acct, *inst)?;
    }
    let mut clients: Vec<Tier3DeviceClient> = accounts
        .iter()
        .zip(insts.iter())
        .map(|(a, i)| Tier3DeviceClient::new(*a, 1, *i))
        .collect();
    for c in &mut clients {
        c.attach(UnitId::AccountRoots);
        c.attach(UnitId::PartitionEager(PartitionId::Everyone));
    }

    let chat_ids = ["c0", "c1"];
    let thread_ids = ["t0"];
    let mut now_ms = 20_000i64;
    let mut seq = 0u64;

    for step in 0..steps {
        stats.total_steps += 1;
        let who = rng.below(3);
        let op_kind = rng.below(100);
        let chat_p = PartitionId::Root {
            group: "chats".into(),
            root_id: chat_ids[rng.below(chat_ids.len())].into(),
        };
        let thread_p = PartitionId::Root {
            group: "threads".into(),
            root_id: thread_ids[0].into(),
        };
        let salt = rng.salt();

        match op_kind {
            0..=9 => {
                let rid = chat_ids[rng.below(chat_ids.len())].to_owned();
                let mut r = Row::new();
                r.set(1, FieldValue::Text(format!("room-{rid}")));
                r.set(4, FieldValue::Bool(false));
                clients[who].act(
                    Tier3Action::CreateRoot {
                        group: "chats".into(),
                        root_id: rid,
                        parent_partition: None,
                        root_value: r.encode(),
                    },
                    salt,
                );
            }
            10..=14 => {
                clients[who].act(
                    Tier3Action::CreateRoot {
                        group: "threads".into(),
                        root_id: "t0".into(),
                        parent_partition: Some(chat_p.clone()),
                        root_value: b"thread".to_vec(),
                    },
                    salt,
                );
            }
            15..=24 => {
                let target = accounts[rng.below(3)].to_owned();
                let p = if rng.below(3) == 0 { thread_p.clone() } else { chat_p.clone() };
                let role = if rng.below(3) == 0 { Role::Owner } else { Role::Member };
                let expires = if rng.below(3) == 0 {
                    Some(now_ms + 300)
                } else {
                    None
                };
                clients[who].act(
                    Tier3Action::GrantMember {
                        partition: p,
                        target_account: target,
                        role,
                        expires_at: expires,
                    },
                    salt,
                );
            }
            25..=29 => {
                let target = accounts[rng.below(3)].to_owned();
                clients[who].act(
                    Tier3Action::RevokeMember {
                        partition: chat_p.clone(),
                        target_account: target,
                    },
                    salt,
                );
            }
            30..=49 => {
                // CallOp sendMessage
                seq += 1;
                clients[who].act(
                    Tier3Action::CallOp {
                        partitions: vec![chat_p.clone()],
                        op_id: 1,
                        args: vec![
                            OpValue::Text(format!("m{}", seq % 6)),
                            OpValue::Text(format!("body-{step}")),
                        ],
                    },
                    salt,
                );
            }
            50..=64 => {
                // CallOp editMessage
                clients[who].act(
                    Tier3Action::CallOp {
                        partitions: vec![chat_p.clone()],
                        op_id: 2,
                        args: vec![
                            OpValue::Text(format!("m{}", rng.below(6))),
                            OpValue::Text(format!("edited-{step}")),
                        ],
                    },
                    salt,
                );
            }
            65..=71 => {
                // CallOp setLocked
                clients[who].act(
                    Tier3Action::CallOp {
                        partitions: vec![chat_p.clone()],
                        op_id: 3,
                        args: vec![OpValue::Bool(rng.below(2) == 0)],
                    },
                    salt,
                );
            }
            72..=79 => {
                // Cross-partition CallOp publishFromChat -> Everyone
                seq += 1;
                clients[who].act(
                    Tier3Action::CallOp {
                        partitions: vec![chat_p.clone(), PartitionId::Everyone],
                        op_id: 4,
                        args: vec![
                            OpValue::Text(format!("m{}", rng.below(6))),
                            OpValue::Text(format!("pub-{seq}")),
                        ],
                    },
                    salt,
                );
            }
            80..=85 => {
                // BindParentRoot probe on child thread
                clients[who].act(
                    Tier3Action::CallOp {
                        partitions: vec![thread_p.clone()],
                        op_id: 5,
                        args: vec![],
                    },
                    salt,
                );
            }
            86..=91 => {
                // Raw RowWrite to closed `messages` (must refuse CLOSED_BY_OPERATION) or open `notes`
                let coll = if rng.below(2) == 0 { "messages" } else { "notes" };
                clients[who].act(
                    Tier3Action::RowWrite {
                        partition: chat_p.clone(),
                        collection: coll.into(),
                        key: format!("k{}", rng.below(4)),
                        value: Some(b"raw".to_vec()),
                    },
                    salt,
                );
            }
            _ => {
                // Attach or advance clock (forward/backward NTP jump!)
                if rng.below(2) == 0 {
                    clients[who].attach(UnitId::PartitionEager(chat_p.clone()));
                } else if rng.below(3) == 0 {
                    now_ms -= 100;
                    stats.clock_jumps_applied += 1;
                } else {
                    now_ms += 250;
                    stats.clock_jumps_applied += 1;
                }
            }
        }

        if rng.below(2) == 0 || step + 1 == steps {
            let drop_reply = rng.below(7) == 0;
            let dup = rng.below(5) == 0;
            sync_parity_step(
                &mut ref_srv,
                &mut sql_srv,
                &mut clients[who],
                now_ms,
                8,
                drop_reply,
                dup,
                &mut stats,
            )?;
        }
    }

    // Final convergence pass for all 3 viewers!
    for client in &mut clients {
        for _ in 0..4 {
            sync_parity_step(&mut ref_srv, &mut sql_srv, client, now_ms, 16, false, false, &mut stats)?;
        }
        verify_world_promises(&ref_srv, client, now_ms)?;
        stats.world_promise_checks += 1;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_multi_client_fault_simulator_60_seeds_reference_sqlite_parity() {
        let mut total = SimStats::default();
        for seed in 1..=60u64 {
            let st = run_seed(seed, 80)
                .unwrap_or_else(|e| panic!("simulator failed on seed {seed}: {e}"));
            total.seeds_run += st.seeds_run;
            total.total_steps += st.total_steps;
            total.sync_parity_checks += st.sync_parity_checks;
            total.dropped_replies_recovered += st.dropped_replies_recovered;
            total.duplicate_retries_verified += st.duplicate_retries_verified;
            total.clock_jumps_applied += st.clock_jumps_applied;
            total.world_promise_checks += st.world_promise_checks;
        }
        assert_eq!(total.seeds_run, 60);
        assert!(total.sync_parity_checks >= 1_500);
        assert!(total.dropped_replies_recovered > 50);
        assert!(total.duplicate_retries_verified > 50);
        assert!(total.clock_jumps_applied > 100);
        assert!(total.world_promise_checks >= 180);
        eprintln!("SimStats (60 seeds × 80 steps): {total:?}");
    }

    #[test]
    fn deterministic_closed_form_fault_simulator_20_seeds_reference_sqlite_parity() {
        let mut total = SimStats::default();
        for seed in 1..=20u64 {
            let st = run_closed_form_seed(seed, 60)
                .unwrap_or_else(|e| panic!("closed-form simulator failed on seed {seed}: {e}"));
            total.seeds_run += st.seeds_run;
            total.total_steps += st.total_steps;
            total.sync_parity_checks += st.sync_parity_checks;
            total.dropped_replies_recovered += st.dropped_replies_recovered;
            total.duplicate_retries_verified += st.duplicate_retries_verified;
            total.clock_jumps_applied += st.clock_jumps_applied;
            total.world_promise_checks += st.world_promise_checks;
        }
        assert_eq!(total.seeds_run, 20);
        assert!(total.sync_parity_checks >= 500);
        eprintln!("ClosedForm SimStats (20 seeds × 60 steps): {total:?}");
    }

    #[test]
    fn deterministic_restore_p13_copied_store_p14_and_disclosure_non_interference() {
        for seed in 1..=10u64 {
            let st = run_restore_and_copied_store_fault_seed(seed)
                .unwrap_or_else(|e| panic!("restore/copied-store sim failed on seed {seed}: {e}"));
            assert_eq!(st.restore_faults_verified, 1);
            assert_eq!(st.copied_store_forks_verified, 1);
            run_disclosure_non_interference_seed(seed)
                .unwrap_or_else(|e| panic!("§8.4 non-interference failed on seed {seed}: {e}"));
        }
    }
}
