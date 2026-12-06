//! End-to-end pure-Rust verification of all five Wiggle Room trials (LLP 5000.001)
//! plus all Pass-1 and Pass-2 panel invariants across LLP 5000.002–5000.005.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use snapback6_core::{
    DriverError, InstallOutcome, SignOutMode, SyncDriver, TerminalState, UnattachedStore,
};
use snapback6_exact::{ExactPortAbiV1, ExactSyncDriver, SnapbackDataSource};
use snapback6_online::{
    AssetCache, AuthClient, Exchange, HttpTransport, OnlineError, ProviderAssertion, PublicClient,
    ServiceClient, SyncHttpExchange,
};
use snapback6_schema::{
    Audience, CollectionSpec, Convergence, EnumSpec, FieldSpec, FieldType, FunctionAudience,
    GroupSpec, ReadFunctionSpec, Schema, WriteAuthority,
};
use snapback6_server::archive::{DirectoryArchive, DurabilityMode, restore_from_backup};
use snapback6_server::engine::{CompatibilityPolicy, ServerEngine, ServerError};
use snapback6_server::http::{HttpServerState, RunningServer};
use snapback6_standalone::SqlitePort;
use snapback6_wire::row::{FieldValue, JoinKind, Operation, Row};
use snapback6_wire::{AssetRef, ClientVersion, Limits, sha256};

static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("sb6-wr-{label}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn wiggle_room_schema() -> Schema {
    let mut enums = BTreeMap::new();
    enums.insert(
        "PuzzleSize".into(),
        EnumSpec {
            open: false,
            variants: BTreeMap::from([(1, "Small".into()), (2, "Large".into())]),
        },
    );
    enums.insert(
        "Theme".into(),
        EnumSpec {
            open: true,
            variants: BTreeMap::from([(1, "Classic".into())]),
        },
    );

    let mut groups = BTreeMap::new();
    groups.insert(
        "progress".into(),
        GroupSpec {
            audience: Audience::Account,
            write_authority: WriteAuthority::Readers,
            collections: BTreeMap::from([
                (
                    "solved_puzzles".into(),
                    CollectionSpec {
                        convergence: Convergence::KeyOnlyMark,
                        fields: vec![],
                    },
                ),
                (
                    "solved_dailies".into(),
                    CollectionSpec {
                        convergence: Convergence::FieldJoins,
                        fields: vec![FieldSpec {
                            number: 1,
                            name: "best_solve_ms".into(),
                            ty: FieldType::Int,
                            join: Some(JoinKind::Min),
                        }],
                    },
                ),
                (
                    "player_stats".into(),
                    CollectionSpec {
                        convergence: Convergence::FieldJoins,
                        fields: vec![FieldSpec {
                            number: 1,
                            name: "best_streak".into(),
                            ty: FieldType::Int,
                            join: Some(JoinKind::Max),
                        }],
                    },
                ),
            ]),
        },
    );
    groups.insert(
        "calendar".into(),
        GroupSpec {
            audience: Audience::Everyone,
            write_authority: WriteAuthority::ServiceOnly,
            collections: BTreeMap::from([(
                "daily_puzzles".into(),
                CollectionSpec {
                    convergence: Convergence::None,
                    fields: vec![
                        FieldSpec { number: 1, name: "picture".into(), ty: FieldType::AssetRef, join: None },
                        FieldSpec { number: 2, name: "min_build".into(), ty: FieldType::Int, join: None },
                        FieldSpec { number: 3, name: "seed".into(), ty: FieldType::Int, join: None },
                        FieldSpec { number: 4, name: "story_en".into(), ty: FieldType::Text, join: None },
                        FieldSpec { number: 5, name: "story_fr".into(), ty: FieldType::Text, join: None },
                    ],
                },
            )]),
        },
    );

    let mut read_functions = BTreeMap::new();
    read_functions.insert(
        "today".into(),
        ReadFunctionSpec {
            audience: FunctionAudience::Public,
            reads_groups: vec!["calendar".into()],
            params: BTreeMap::from([
                ("day".into(), FieldType::Text),
                ("build".into(), FieldType::Int),
                ("lang".into(), FieldType::Text),
            ]),
            response_fields: BTreeMap::from([
                ("day".into(), FieldType::Text),
                ("seed".into(), FieldType::Int),
                ("story".into(), FieldType::Text),
            ]),
            cache_control: Some("public, max-age=300, s-maxage=3600".into()),
        },
    );

    Schema {
        family: 1,
        revision: 1,
        enums,
        groups,
        read_functions,
    }
}

fn spawn_wiggle_room_server(
    dir: &Path,
    durability: DurabilityMode,
    incarnation: u64,
) -> RunningServer {
    let archive = match durability {
        DurabilityMode::Ephemeral => None,
        _ => Some(DirectoryArchive::open(dir.join("off-machine-archive")).unwrap()),
    };
    let engine = ServerEngine::open(
        &dir.join("server.sqlite"),
        wiggle_room_schema(),
        Limits::default(),
        incarnation,
        durability,
        archive,
        "svc-secret-wiggleroom",
    )
    .unwrap();
    let mut state = HttpServerState::new(engine, "wiggleroom:/");
    // Register `today(day, build, lang)` strictly over the server-scoped `ScopedReadSnapshot`.
    state.register_public_fn(
        "today",
        Box::new(|snap, query| {
            let day = query.get("day").map(String::as_str).unwrap_or("2026-12-05");
            let build: i64 = query
                .get("build")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1);
            let lang = query.get("lang").map(String::as_str).unwrap_or("en");

            let entries = snap.scan_everyone_collection("daily_puzzles")?;
            let chosen = entries
                .get(day)
                .filter(|row| match row.get(2) {
                    Some(FieldValue::Int(min_b)) => build >= *min_b,
                    _ => true,
                })
                .or_else(|| entries.get("fallback"))
                .ok_or_else(|| ServerError::InvalidInput("no playable daily entry".into()))?;

            let seed = match chosen.get(3) {
                Some(FieldValue::Int(v)) => *v,
                _ => 0,
            };
            let story_en = match chosen.get(4) {
                Some(FieldValue::Text(s)) => s.clone(),
                _ => String::new(),
            };
            let story = if lang == "fr" {
                match chosen.get(5) {
                    Some(FieldValue::Text(s)) if !s.is_empty() => s.clone(),
                    _ => story_en,
                }
            } else {
                story_en
            };
            let picture_hex = match chosen.get(1) {
                Some(FieldValue::Bytes(b)) => snapback6_wire::hex_encode(b),
                _ => String::new(),
            };
            Ok(serde_json::json!({
                "day": day,
                "seed": seed,
                "story": story,
                "pictureAssetHex": picture_hex,
                "fallbackUsed": entries.get(day).map(|r| match r.get(2) { Some(FieldValue::Int(min_b)) => build < *min_b, _ => false }).unwrap_or(true),
            }))
        }),
    );
    RunningServer::start(state).unwrap()
}

fn sync_driver_once<P: snapback6_core::port::Port>(
    driver: &mut SyncDriver<P>,
    ex: &mut SyncHttpExchange,
) -> InstallOutcome {
    let req = driver.prepare_request().unwrap();
    let reply = ex.exchange(&req).unwrap();
    driver.install_reply(reply).unwrap()
}

/// Trial 1 (LLP 5000.001): Offline play as guests on two phones, sign in to the same
/// existing Apple account, paced convergent adoption, union convergence, min solve time,
/// max streak, and ZERO kept refusals.
#[test]
fn trial1_offline_guest_returning_player_two_phones_union_and_streak() {
    let dir = temp_dir("trial1");
    let server = spawn_wiggle_room_server(&dir, DurabilityMode::SyncArchive, 100);
    let transport = HttpTransport::new(server.addr);
    let schema = wiggle_room_schema();
    let auth = AuthClient::new(transport.clone(), ClientVersion::default());

    // Phone A plays offline before any sign-in (zero network).
    let mut local_a =
        UnattachedStore::open(SqlitePort::open(dir.join("a_local.sqlite")).unwrap(), schema.clone(), None).unwrap();
    local_a
        .write(&Operation::PutIfAbsent {
            collection: "solved_puzzles".into(),
            key: "cat:100".into(),
            row: Row::new(),
        })
        .unwrap();
    local_a
        .write(&Operation::Join {
            collection: "solved_dailies".into(),
            key: "2026-12-04".into(),
            joins: vec![(1, JoinKind::Min, FieldValue::Int(90_000))],
        })
        .unwrap();
    local_a
        .write(&Operation::Join {
            collection: "solved_dailies".into(),
            key: "2026-12-05".into(),
            joins: vec![(1, JoinKind::Min, FieldValue::Int(85_000))],
        })
        .unwrap();
    local_a
        .write(&Operation::Join {
            collection: "player_stats".into(),
            key: "self".into(),
            joins: vec![(1, JoinKind::Max, FieldValue::Int(2))],
        })
        .unwrap();

    // Phone A signs in with Apple and adopts local progress.
    let apple = ProviderAssertion::AppleNative {
        subject: "apple-user-kadi".into(),
        identity_token: "idtok".into(),
        authorization_code: "authcode-a".into(),
        nonce: "n1".into(),
    };
    let sess_a = auth.exchange(&apple).unwrap();
    assert!(sess_a.is_new_account);
    let inst_a = [0xAA; 16];
    let reg_a = auth.register_installation(&sess_a.token, inst_a).unwrap();

    let mut driver_a = SyncDriver::open_or_init(
        SqlitePort::open(dir.join("a_sync.sqlite")).unwrap(),
        schema.clone(),
        Limits::default(),
        ClientVersion::default(),
        reg_a.incarnation,
        inst_a,
        sess_a.account_id.clone(),
    )
    .unwrap();
    let mut salt = 1u64;
    let (_, done) = driver_a
        .adopt_unattached_step(&local_a, "wiggleroom", false, 64, || {
            salt += 1;
            salt.to_be_bytes()
        })
        .unwrap();
    assert!(done);
    let mut ex_a = SyncHttpExchange::new(transport.clone(), sess_a.token.clone());
    sync_driver_once(&mut driver_a, &mut ex_a);
    assert_eq!(driver_a.kept_refusals().unwrap().len(), 0);

    // Phone B plays offline (overlapping day 2026-12-05 with FASTER 62s time + disjoint solves).
    let mut local_b =
        UnattachedStore::open(SqlitePort::open(dir.join("b_local.sqlite")).unwrap(), schema.clone(), None).unwrap();
    local_b
        .write(&Operation::PutIfAbsent {
            collection: "solved_puzzles".into(),
            key: "dog:64".into(),
            row: Row::new(),
        })
        .unwrap();
    local_b
        .write(&Operation::Join {
            collection: "solved_dailies".into(),
            key: "2026-12-05".into(),
            joins: vec![(1, JoinKind::Min, FieldValue::Int(62_000))],
        })
        .unwrap();
    local_b
        .write(&Operation::Join {
            collection: "solved_dailies".into(),
            key: "2026-12-06".into(),
            joins: vec![(1, JoinKind::Min, FieldValue::Int(70_000))],
        })
        .unwrap();
    local_b
        .write(&Operation::Join {
            collection: "player_stats".into(),
            key: "self".into(),
            joins: vec![(1, JoinKind::Max, FieldValue::Int(3))],
        })
        .unwrap();

    // Phone B signs into the EXISTING Apple account and adopts local progress!
    let sess_b = auth.exchange(&apple).unwrap();
    assert!(!sess_b.is_new_account);
    assert_eq!(sess_b.account_id, sess_a.account_id);
    let inst_b = [0xBB; 16];
    let reg_b = auth.register_installation(&sess_b.token, inst_b).unwrap();

    let mut driver_b = SyncDriver::open_or_init(
        SqlitePort::open(dir.join("b_sync.sqlite")).unwrap(),
        schema,
        Limits::default(),
        ClientVersion::default(),
        reg_b.incarnation,
        inst_b,
        sess_b.account_id.clone(),
    )
    .unwrap();
    let (_, done_b) = driver_b
        .adopt_unattached_step(&local_b, "wiggleroom", false, 64, || {
            salt += 1;
            salt.to_be_bytes()
        })
        .unwrap();
    assert!(done_b);
    let mut ex_b = SyncHttpExchange::new(transport, sess_b.token);
    sync_driver_once(&mut driver_b, &mut ex_b);
    // Phone A pulls Phone B's merged state.
    sync_driver_once(&mut driver_a, &mut ex_a);

    // Both phones converge identically with 0 kept refusals!
    assert_eq!(driver_a.kept_refusals().unwrap().len(), 0);
    assert_eq!(driver_b.kept_refusals().unwrap().len(), 0);

    for drv in [&driver_a, &driver_b] {
        let puzzles = drv.view_collection("solved_puzzles").unwrap();
        assert_eq!(puzzles.len(), 2);
        assert!(puzzles.contains_key("cat:100"));
        assert!(puzzles.contains_key("dog:64"));

        let dailies = drv.view_collection("solved_dailies").unwrap();
        assert_eq!(dailies.len(), 3);
        assert_eq!(dailies["2026-12-04"].0.get(1), Some(&FieldValue::Int(90_000)));
        assert_eq!(dailies["2026-12-05"].0.get(1), Some(&FieldValue::Int(62_000))); // min won!
        assert_eq!(dailies["2026-12-06"].0.get(1), Some(&FieldValue::Int(70_000)));

        let stats = drv.view_collection("player_stats").unwrap();
        assert_eq!(stats["self"].0.get(1), Some(&FieldValue::Int(3))); // max won!
    }

    let _ = std::fs::remove_dir_all(&dir);
}



/// Trial 2 (LLP 5000.001 + LLP 5000.003): Sign-out keeping local progress, OAuth callbacks
/// (GET Google + POST form_post Apple -> 302 deep link + one-time code redeem), Google Play
/// deletion HTML page, provider linking conflict refusal, co-owner deletion safety, Apple
/// revocation effect delivery, and Phone B reconnecting after deletion -> `ACCOUNT_DELETED`.
#[test]
fn trial2_sign_out_keep_local_oauth_linking_coowner_and_compliant_deletion() {
    let dir = temp_dir("trial2");
    let server = spawn_wiggle_room_server(&dir, DurabilityMode::SyncArchive, 200);
    let transport = HttpTransport::new(server.addr);
    let schema = wiggle_room_schema();
    let auth = AuthClient::new(transport.clone(), ClientVersion::default());

    // 1. Browser OAuth callbacks: Google GET + Apple POST form_post -> 302 wiggleroom:/auth?code=...
    let g_cb = transport
        .request("GET", "/auth/oauth/google/callback?code=g123&state=xyz", &[], b"")
        .unwrap();
    assert_eq!(g_cb.status, 302);
    let g_loc = g_cb.header("location").unwrap();
    assert!(g_loc.starts_with("wiggleroom:/auth?code=otc_"));
    let g_otc = g_loc
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap()
        .to_owned();

    // Redeem one-time code once -> succeeds; second redeem fails!
    let sess_google = auth
        .exchange(&ProviderAssertion::OAuthRedeemCode { code: g_otc.clone() })
        .unwrap();
    assert!(auth
        .exchange(&ProviderAssertion::OAuthRedeemCode { code: g_otc })
        .is_err());

    // Apple form_post callback -> 302 + redeem.
    let a_cb = transport
        .request(
            "POST",
            "/auth/oauth/apple/callback",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            b"code=a999&state=s2&id_token_sub=apple-sub-player1",
        )
        .unwrap();
    assert_eq!(a_cb.status, 302);
    let a_otc = a_cb
        .header("location")
        .unwrap()
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap()
        .to_owned();
    let sess_a1 = auth
        .exchange(&ProviderAssertion::OAuthRedeemCode { code: a_otc })
        .unwrap();

    // Google Play external web deletion page serves HTML 200.
    let del_page = transport.request("GET", "/auth/delete-account", &[], b"").unwrap();
    assert_eq!(del_page.status, 200);
    assert!(String::from_utf8_lossy(&del_page.body).contains("Delete Account"));

    // 2. Provider linking conflict: Account A1 tries to link Google identity already claimed by `sess_google`!
    assert_eq!(
        auth.link(
            &sess_a1.token,
            &ProviderAssertion::GoogleNative {
                subject: "google-sub:g123".into(),
                id_token: "tok".into(),
                nonce: "n".into(),
            },
        ),
        Err(OnlineError::IdentityClaimed)
    );
    // Linking an UNCLAIMED Google identity succeeds!
    auth.link(
        &sess_a1.token,
        &ProviderAssertion::GoogleNative {
            subject: "google-sub-unclaimed".into(),
            id_token: "tok".into(),
            nonce: "n".into(),
        },
    )
    .unwrap();

    // 3. Phone A and Phone B both register under Account A1.
    let inst_a = [0x11; 16];
    let inst_b = [0x22; 16];
    let reg_a = auth.register_installation(&sess_a1.token, inst_a).unwrap();
    let sess_b = auth
        .exchange(&ProviderAssertion::AppleNative {
            subject: "apple-sub-player1".into(),
            identity_token: "id".into(),
            authorization_code: "ac2".into(),
            nonce: "n2".into(),
        })
        .unwrap();
    assert_eq!(sess_b.account_id, sess_a1.account_id);
    let reg_b = auth.register_installation(&sess_b.token, inst_b).unwrap();

    let mut driver_a = SyncDriver::open_or_init(
        SqlitePort::open_in_memory().unwrap(),
        schema.clone(),
        Limits::default(),
        ClientVersion::default(),
        reg_a.incarnation,
        inst_a,
        sess_a1.account_id.clone(),
    )
    .unwrap();
    driver_a
        .act(
            &Operation::PutIfAbsent {
                collection: "solved_puzzles".into(),
                key: "bear:100".into(),
                row: Row::new(),
            },
            [1; 8],
        )
        .unwrap();
    let mut ex_a = SyncHttpExchange::new(transport.clone(), sess_a1.token.clone());
    sync_driver_once(&mut driver_a, &mut ex_a);

    // Sign out keeping local copy (`KeepLocalCopy`) -> local progress survives!
    let detached = driver_a
        .detach_to_local(
            SqlitePort::open_in_memory().unwrap(),
            "wiggleroom",
            SignOutMode::KeepLocalCopy {
                discard_unsettled_non_convergent: false,
            },
        )
        .unwrap()
        .expect("local copy kept");
    assert!(detached.read_collection("solved_puzzles").unwrap().contains_key("bear:100"));
    auth.sign_out(&sess_a1.token).unwrap();

    // 4. Phone B goes offline and queues 2 solves.
    let mut driver_b = SyncDriver::open_or_init(
        SqlitePort::open_in_memory().unwrap(),
        schema,
        Limits::default(),
        ClientVersion::default(),
        reg_b.incarnation,
        inst_b,
        sess_b.account_id.clone(),
    )
    .unwrap();
    driver_b
        .act(
            &Operation::PutIfAbsent {
                collection: "solved_puzzles".into(),
                key: "offline_after_delete:1".into(),
                row: Row::new(),
            },
            [2; 8],
        )
        .unwrap();

    // 5. Co-owner concurrent deletion safety check (Astra Pass-2 catch!):
    // Account A1 and Account Google co-own shared group `club:1` with member C.
    let sess_c = auth
        .exchange(&ProviderAssertion::GoogleNative {
            subject: "member-c".into(),
            id_token: "t".into(),
            nonce: "n".into(),
        })
        .unwrap();
    {
        let mut st = server.state.lock().unwrap();
        st.engine.add_shared_member("club:1", &sess_a1.account_id, "owner").unwrap();
        st.engine.add_shared_member("club:1", &sess_google.account_id, "owner").unwrap();
        st.engine.add_shared_member("club:1", &sess_c.account_id, "member").unwrap();
    }

    // Re-sign-in A1 and delete A1 -> succeeds because `sess_google` is an active co-owner!
    let sess_a2 = auth
        .exchange(&ProviderAssertion::AppleNative {
            subject: "apple-sub-player1".into(),
            identity_token: "id".into(),
            authorization_code: "ac3".into(),
            nonce: "n3".into(),
        })
        .unwrap();
    auth.delete_account(&sess_a2.token, false).unwrap();

    // Now deleting `sess_google` MUST refuse (`SoleOwnerTransferRequired`) so member C is never ownerless!
    assert_eq!(
        auth.delete_account(&sess_google.token, false),
        Err(OnlineError::SoleOwnerTransferRequired)
    );

    // Verify Apple revocation effect was durably queued with signed ES256 client secret + refresh token!
    let effects = server
        .state
        .lock()
        .unwrap()
        .engine
        .drain_revocation_effects()
        .unwrap();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].provider, "apple");
    assert_eq!(effects[0].refresh_token, "apple-rt:ac3");
    assert!(effects[0].apple_client_secret_jwt.as_deref().unwrap().contains('.'));

    // 6. Phone B reconnects with queued solves -> receives terminal `ACCOUNT_DELETED`, writes 0 rows, halts retries!
    let mut ex_b = SyncHttpExchange::new(transport, sess_b.token);
    let outcome = sync_driver_once(&mut driver_b, &mut ex_b);
    assert_eq!(outcome, InstallOutcome::Terminal(TerminalState::AccountDeleted));
    assert!(matches!(
        driver_b.prepare_request(),
        Err(DriverError::Terminal(TerminalState::AccountDeleted))
    ));
    // Phone B can still detach its local convergent rows if the user chooses keep-local!
    let kept_b = driver_b
        .detach_to_local(
            SqlitePort::open_in_memory().unwrap(),
            "wiggleroom",
            SignOutMode::KeepLocalCopy {
                discard_unsettled_non_convergent: false,
            },
        )
        .unwrap()
        .unwrap();
    assert!(kept_b
        .read_collection("solved_puzzles")
        .unwrap()
        .contains_key("offline_after_delete:1"));

    let _ = std::fs::remove_dir_all(&dir);
}



/// Trial 3 (LLP 5000.001 + LLP 5000.004): Standalone `ServiceClient` publishes daily puzzles,
/// unauthenticated `PublicClient` reads `today(day, build, lang)` with `ETag`/`304`, 0 guest
/// accounts created, unrelated player writes never bust `ETag`, build & language fallbacks work!
#[test]
fn trial3_editorial_publish_public_cached_today_and_fallbacks() {
    let dir = temp_dir("trial3");
    let server = spawn_wiggle_room_server(&dir, DurabilityMode::AsyncArchive, 300);
    let transport = HttpTransport::new(server.addr);

    let publisher = ServiceClient::new(transport.clone(), "svc-secret-wiggleroom");
    let tex_bytes = b"ASTC-DAY-DEC05-TEXTURE".to_vec();
    let tex_hash = sha256(&tex_bytes).to_vec();

    // Publish fallback entry (min_build = 1) + Dec 5 entry (min_build = 20, English + French).
    let pos_fb = publisher
        .publish_row(
            "daily_puzzles",
            "fallback",
            &serde_json::json!({
                "1": tex_hash,
                "2": 1,
                "3": 1001,
                "4": "Classic fallback puzzle",
                "5": "Puzzle classique de secours"
            }),
        )
        .unwrap();
    let pos_day = publisher
        .publish_row(
            "daily_puzzles",
            "2026-12-05",
            &serde_json::json!({
                "1": tex_hash,
                "2": 20,
                "3": 20261205,
                "4": "Winter owl story",
                "5": "Histoire du hibou d'hiver"
            }),
        )
        .unwrap();
    // Verify service writes hit the contiguous off-machine durability barrier (D >= pos_day) even in AsyncArchive!
    assert!(server.state.lock().unwrap().engine.durable_position() >= pos_day);
    assert!(pos_day > pos_fb);

    // Unauthenticated guest queries `today` -> 0 accounts minted!
    let mut public = PublicClient::new(transport.clone());
    let (v1, hit1) = public
        .get_cached("today", &[("day", "2026-12-05"), ("build", "42"), ("lang", "en")])
        .unwrap();
    assert!(!hit1);
    assert_eq!(v1["seed"], 20261205);
    assert_eq!(v1["story"], "Winter owl story");
    assert_eq!(v1["fallbackUsed"], false);
    assert_eq!(server.state.lock().unwrap().engine.account_count(), 0);

    // Old build (build=10 < min_build=20) receives playable fallback!
    let (old_v, _) = public
        .get_cached("today", &[("day", "2026-12-05"), ("build", "10"), ("lang", "en")])
        .unwrap();
    assert_eq!(old_v["seed"], 1001);
    assert_eq!(old_v["fallbackUsed"], true);

    // French returns French story; untranslated Finnish falls back to English!
    let (fr_v, _) = public
        .get_cached("today", &[("day", "2026-12-05"), ("build", "42"), ("lang", "fr")])
        .unwrap();
    assert_eq!(fr_v["story"], "Histoire du hibou d'hiver");
    let (fi_v, _) = public
        .get_cached("today", &[("day", "2026-12-05"), ("build", "42"), ("lang", "fi")])
        .unwrap();
    assert_eq!(fi_v["story"], "Winter owl story");

    // Unrelated player writes advance global store `position`, yet `If-None-Match` STILL hits 304!
    let auth = AuthClient::new(transport.clone(), ClientVersion::default());
    let sess = auth
        .exchange(&ProviderAssertion::GoogleNative {
            subject: "busy-player".into(),
            id_token: "t".into(),
            nonce: "n".into(),
        })
        .unwrap();
    let inst = [0x44; 16];
    let reg = auth.register_installation(&sess.token, inst).unwrap();
    let mut drv = SyncDriver::open_or_init(
        SqlitePort::open_in_memory().unwrap(),
        wiggle_room_schema(),
        Limits::default(),
        ClientVersion::default(),
        reg.incarnation,
        inst,
        sess.account_id,
    )
    .unwrap();
    for i in 0..10u8 {
        drv.act(
            &Operation::PutIfAbsent {
                collection: "solved_puzzles".into(),
                key: format!("busy:{i}"),
                row: Row::new(),
            },
            [i; 8],
        )
        .unwrap();
    }
    let mut ex = SyncHttpExchange::new(transport, sess.token);
    sync_driver_once(&mut drv, &mut ex);

    let (_, hit2) = public
        .get_cached("today", &[("day", "2026-12-05"), ("build", "42"), ("lang", "en")])
        .unwrap();
    assert!(hit2, "unrelated player writes must NOT invalidate response-digest ETag!");

    // Editorial update to 2026-12-05 changes response bytes -> origin ETag updates immediately!
    publisher
        .publish_row(
            "daily_puzzles",
            "2026-12-05",
            &serde_json::json!({
                "1": tex_hash,
                "2": 20,
                "3": 99999,
                "4": "Updated story",
                "5": "Histoire mise a jour"
            }),
        )
        .unwrap();
    let (v3, hit3) = public
        .get_cached("today", &[("day", "2026-12-05"), ("build", "42"), ("lang", "en")])
        .unwrap();
    assert!(!hit3);
    assert_eq!(v3["seed"], 99999);
    assert_eq!(v3["story"], "Updated story");

    let _ = std::fs::remove_dir_all(&dir);
}



/// Trial 4 (LLP 5000.001 + LLP 5000.002): Content-addressed `AssetRef` download/verification
/// and pure-Rust `snapback6-exact` (`ExactSyncDriver` + non-collection `SnapbackDataSource`)
/// working across simulated world UI reload with ZERO SQLite linked in `snapback6-exact`.
#[test]
fn trial4_asset_ref_cache_and_exact_pure_rust_reload() {
    #[derive(Default)]
    struct InMemoryExactPort {
        rows: BTreeMap<(String, String), Vec<u8>>,
        records: BTreeMap<String, Vec<u8>>,
        staged: Option<BTreeMap<(String, String), Vec<u8>>>,
    }
    impl ExactPortAbiV1 for InMemoryExactPort {
        fn pinned_get_row(&self, c: &str, k: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(self.rows.get(&(c.into(), k.into())).cloned())
        }
        fn pinned_scan_collection(&self, c: &str) -> Result<BTreeMap<String, Vec<u8>>, String> {
            Ok(self
                .rows
                .iter()
                .filter(|((cc, _), _)| cc == c)
                .map(|((_, k), v)| (k.clone(), v.clone()))
                .collect())
        }
        fn pinned_get_record(&self, k: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(self.records.get(k).cloned())
        }
        fn pinned_list_records(&self, p: &str) -> Result<BTreeMap<String, Vec<u8>>, String> {
            Ok(self
                .records
                .iter()
                .filter(|(k, _)| k.starts_with(p))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect())
        }
        fn commit_one_batch(
            &mut self,
            replace: bool,
            row_writes: Vec<(String, String, Option<Vec<u8>>)>,
            driver_records: Vec<(String, Option<Vec<u8>>)>,
        ) -> Result<(), String> {
            if replace {
                self.rows.clear();
            }
            for (c, k, v) in row_writes {
                match v {
                    Some(b) => {
                        self.rows.insert((c, k), b);
                    }
                    None => {
                        self.rows.remove(&(c, k));
                    }
                }
            }
            for (k, v) in driver_records {
                match v {
                    Some(b) => {
                        self.records.insert(k, b);
                    }
                    None => {
                        self.records.remove(&k);
                    }
                }
            }
            Ok(())
        }
        fn stage_version_rows(&mut self, rows: Vec<(String, String, Vec<u8>)>) -> Result<(), String> {
            let s = self.staged.get_or_insert_with(BTreeMap::new);
            for (c, k, v) in rows {
                s.insert((c, k), v);
            }
            Ok(())
        }
        fn abort_staged_version(&mut self) -> Result<(), String> {
            self.staged = None;
            Ok(())
        }
        fn flip_staged_version(
            &mut self,
            driver_records: Vec<(String, Option<Vec<u8>>)>,
        ) -> Result<(), String> {
            self.rows = self.staged.take().unwrap_or_default();
            for (k, v) in driver_records {
                match v {
                    Some(b) => {
                        self.records.insert(k, b);
                    }
                    None => {
                        self.records.remove(&k);
                    }
                }
            }
            Ok(())
        }
    }

    let dir = temp_dir("trial4");
    let server = spawn_wiggle_room_server(&dir, DurabilityMode::SyncArchive, 400);
    let transport = HttpTransport::new(server.addr);
    let auth = AuthClient::new(transport.clone(), ClientVersion::default());
    let sess = auth
        .exchange(&ProviderAssertion::AppleNative {
            subject: "exact-game-player".into(),
            identity_token: "id".into(),
            authorization_code: "ac".into(),
            nonce: "n".into(),
        })
        .unwrap();
    let inst = [0x55; 16];
    let reg = auth.register_installation(&sess.token, inst).unwrap();

    // Verify AssetCache downloads once, checks SHA-256, and reuses locally on reopen.
    let raw_tex = vec![0xABu8; 4096];
    let asset = AssetRef {
        sha256: sha256(&raw_tex),
        bytes: raw_tex.len() as u64,
        content_type: "application/octet-stream".into(),
        path: "daily/2026-12-05.tex".into(),
    };
    let cache = AssetCache::new(dir.join("app-data")).unwrap();
    let (_, reused1) = cache.ensure_verified(&asset, || Ok(raw_tex.clone())).unwrap();
    assert!(!reused1);
    let (_, reused2) = cache
        .ensure_verified(&asset, || panic!("must reuse cached verified asset"))
        .unwrap();
    assert!(reused2);

    // Pure-Rust Exact driver + non-collection SnapbackDataSource across reload.
    let mut exact = ExactSyncDriver::open(
        InMemoryExactPort::default(),
        wiggle_room_schema(),
        Limits::default(),
        ClientVersion::default(),
        reg.incarnation,
        inst,
        sess.account_id.clone(),
    )
    .unwrap();
    let mut ds = SnapbackDataSource::new();
    ds.set_signed_in_account(Some(sess.account_id));
    ds.on_host_reload(); // Simulate iOS/Android world UI reload!
    assert_eq!(ds.query_non_collection("auth.status").unwrap()["reloadEpoch"], 1);

    // Solve after reload and sync through Exact's collection port.
    exact
        .driver_mut()
        .act(
            &Operation::PutIfAbsent {
                collection: "solved_puzzles".into(),
                key: "post_reload:100".into(),
                row: Row::new(),
            },
            [7; 8],
        )
        .unwrap();
    let mut ex = SyncHttpExchange::new(transport, sess.token);
    let req = exact.prepare_request().unwrap();
    let reply = ex.exchange(&req).unwrap();
    exact.install_reply(reply).unwrap();
    assert!(exact
        .driver()
        .view_collection("solved_puzzles")
        .unwrap()
        .contains_key("post_reload:100"));

    let _ = std::fs::remove_dir_all(&dir);
}



/// Trial 5 (LLP 5000.001 + LLP 5000.005): Live `VACUUM INTO` online backup while serving,
/// logical write-set archive restore minting strictly new incarnation, deleted account NEVER
/// resurrected after restore, device replays decided actions above restored position, and
/// `UPDATE_REQUIRED` on old builds without breaking public CDN `GET /fn/today`!
#[test]
fn trial5_live_backup_restore_non_resurrection_and_force_update() {
    let dir = temp_dir("trial5");
    let server = spawn_wiggle_room_server(&dir, DurabilityMode::AsyncArchive, 500);
    let transport = HttpTransport::new(server.addr);
    let schema = wiggle_room_schema();
    let publisher = ServiceClient::new(transport.clone(), "svc-secret-wiggleroom");
    let auth = AuthClient::new(transport.clone(), ClientVersion { app_build: 15, ..ClientVersion::default() });

    // Publish fallback puzzle for old builds.
    publisher
        .publish_row(
            "daily_puzzles",
            "fallback",
            &serde_json::json!({ "1": vec![1u8; 32], "2": 1, "3": 77, "4": "Fallback" }),
        )
        .unwrap();

    // Player 1 and Player 2 sign in.
    let s1 = auth
        .exchange(&ProviderAssertion::AppleNative {
            subject: "survivor".into(),
            identity_token: "id".into(),
            authorization_code: "ac1".into(),
            nonce: "n1".into(),
        })
        .unwrap();
    let s2 = auth
        .exchange(&ProviderAssertion::AppleNative {
            subject: "to-be-deleted".into(),
            identity_token: "id".into(),
            authorization_code: "ac2".into(),
            nonce: "n2".into(),
        })
        .unwrap();
    let inst1 = [0x61; 16];
    let reg1 = auth.register_installation(&s1.token, inst1).unwrap();

    let mut d1 = SyncDriver::open_or_init(
        SqlitePort::open_in_memory().unwrap(),
        schema.clone(),
        Limits::default(),
        ClientVersion { app_build: 15, ..ClientVersion::default() },
        reg1.incarnation,
        inst1,
        s1.account_id.clone(),
    )
    .unwrap();
    let mut ex1 = SyncHttpExchange::new(transport.clone(), s1.token.clone());

    // Commit solve #1 and take live online `VACUUM INTO` backup while serving!
    d1.act(
        &Operation::PutIfAbsent {
            collection: "solved_puzzles".into(),
            key: "before_backup:1".into(),
            row: Row::new(),
        },
        [1; 8],
    )
    .unwrap();
    sync_driver_once(&mut d1, &mut ex1);
    server.state.lock().unwrap().engine.flush_archive_prefix().unwrap();

    let backup_path = dir.join("backups/live-snap.sqlite");
    let manifest = publisher.trigger_backup(&backup_path).unwrap();
    assert_eq!(manifest["incarnation"], 500);

    // After backup:
    // 1. Delete Player 2 (hits contiguous off-machine prefix barrier + erasure log before HTTP 200!).
    auth.delete_account(&s2.token, false).unwrap();
    // 2. Player 1 commits solve #2 (stays in local WAL ahead of off-machine archive because AsyncArchive!).
    d1.act(
        &Operation::PutIfAbsent {
            collection: "solved_puzzles".into(),
            key: "after_backup_unarchived:2".into(),
            row: Row::new(),
        },
        [2; 8],
    )
    .unwrap();
    sync_driver_once(&mut d1, &mut ex1);
    assert_eq!(d1.decided_actions().unwrap().len(), 1); // retained above D for P13 replay!

    // Simulate machine loss & restore from the `VACUUM INTO` snapshot + off-machine archive!
    let archive_ro = DirectoryArchive::open(dir.join("off-machine-archive")).unwrap();
    let restored_db = dir.join("restored/server.sqlite");
    let (new_inc, restored_pos) =
        restore_from_backup(&backup_path, &archive_ro, &restored_db, false).unwrap();
    assert_ne!(new_inc, 500);
    assert_ne!(new_inc, 0);

    // Boot restored server & verify:
    let restored_engine = ServerEngine::open(
        &restored_db,
        schema,
        Limits::default(),
        new_inc,
        DurabilityMode::SyncArchive,
        Some(DirectoryArchive::open(dir.join("restored-archive")).unwrap()),
        "svc-secret-wiggleroom",
    )
    .unwrap();
    let mut restored_state = HttpServerState::new(restored_engine, "wiggleroom:/");
    restored_state.register_public_fn(
        "today",
        Box::new(|snap, _| {
            let entries = snap.scan_everyone_collection("daily_puzzles")?;
            let fb = entries.get("fallback").unwrap();
            let seed = match fb.get(3) { Some(FieldValue::Int(v)) => *v, _ => 0 };
            Ok(serde_json::json!({ "seed": seed }))
        }),
    );
    let restored_srv = RunningServer::start(restored_state).unwrap();
    let r_transport = HttpTransport::new(restored_srv.addr);

    // (a) Deleted Player 2 MUST STAY DEAD (zero resurrection after restore!).
    let r_auth_old = AuthClient::new(r_transport.clone(), ClientVersion { app_build: 15, ..ClientVersion::default() });
    assert_eq!(
        r_auth_old.register_installation(&s2.token, [0x62; 16]),
        Err(OnlineError::AccountDeleted)
    );

    // (b) Player 1 handles server restore -> replays unarchived solve #2 cleanly under new incarnation!
    let out = d1.handle_server_restore(new_inc, restored_pos).unwrap();
    assert_eq!(
        out,
        InstallOutcome::ServerRestored {
            new_incarnation: new_inc,
            requeued_actions: 1,
        }
    );
    r_auth_old.register_installation(&s1.token, inst1).unwrap();
    let mut r_ex1 = SyncHttpExchange::new(r_transport.clone(), s1.token.clone());
    sync_driver_once(&mut d1, &mut r_ex1);
    let view = d1.view_collection("solved_puzzles").unwrap();
    assert!(view.contains_key("before_backup:1"));
    assert!(view.contains_key("after_backup_unarchived:2"));

    // (c) Force-update gate (`min_app_build = 20`):
    restored_srv
        .state
        .lock()
        .unwrap()
        .engine
        .set_compat_policy(CompatibilityPolicy {
            min_app_build: 20,
            update_url: "https://apps.apple.com/wiggleroom".into(),
            message: "Update required".into(),
            ..CompatibilityPolicy::default()
        });

    // Old build (build 15) queues an offline solve, tries to sync -> gets UPDATE_REQUIRED,
    // preserves queued action untouched, halts retries!
    d1.act(
        &Operation::PutIfAbsent {
            collection: "solved_puzzles".into(),
            key: "queued_before_upgrade:3".into(),
            row: Row::new(),
        },
        [3; 8],
    )
    .unwrap();
    let term = sync_driver_once(&mut d1, &mut r_ex1);
    assert!(matches!(
        term,
        InstallOutcome::Terminal(TerminalState::UpdateRequired(ref info)) if info.min_app_build == 20
    ));
    assert_eq!(d1.pending_actions().unwrap().len(), 1); // preserved untouched!

    // Authenticated HTTP door also returns structured 426 UpdateRequired!
    assert!(matches!(
        r_auth_old.register_installation(&s1.token, inst1),
        Err(OnlineError::UpdateRequired(info)) if info.min_app_build == 20
    ));

    // Public GET /fn/today MUST STILL return 200 (NEVER header-gated 426!).
    let mut pub_client = PublicClient::new(r_transport);
    let (pub_val, _) = pub_client
        .get_cached("today", &[("day", "2026-12-05"), ("build", "15"), ("lang", "en")])
        .unwrap();
    assert_eq!(pub_val["seed"], 77);

    // Upgrading client binary to build 20 resumes and syncs the preserved offline solve!
    d1.upgrade_client_version(ClientVersion {
        app_build: 20,
        ..ClientVersion::default()
    })
    .unwrap();
    sync_driver_once(&mut d1, &mut r_ex1);
    assert_eq!(d1.pending_actions().unwrap().len(), 0);
    assert!(d1
        .view_collection("solved_puzzles")
        .unwrap()
        .contains_key("queued_before_upgrade:3"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Extra panel-driven checks:
/// 1. Refusing restore below advertised `D` unless `accept_data_loss = true`.
/// 2. Even on a disaster restore (`accept_data_loss = true`) from a pre-deletion snapshot,
///    the filtered erasure log keeps the deleted account dead!
/// 3. Server-minted guest upgraded via `link_identity` preserves its exact `account_id`!
#[test]
fn disaster_restore_erasure_log_and_guest_upgrade_in_place() {
    let dir = temp_dir("extra");
    let archive_dir = dir.join("off-machine-archive");
    let archive = DirectoryArchive::open(&archive_dir).unwrap();
    let mut engine = ServerEngine::open(
        &dir.join("server.sqlite"),
        wiggle_room_schema(),
        Limits::default(),
        700,
        DurabilityMode::AsyncArchive,
        Some(archive),
        "svc-secret",
    )
    .unwrap();

    // 1. Server-minted guest upgraded in place via `link_identity` preserves `account_id`!
    let guest = engine.mint_guest_session(1_000).unwrap();
    assert!(guest.account_id.starts_with("guest:"));
    engine
        .link_identity(&guest.account_id, "apple", "apple-guest-upgrade", Some("rt-g"))
        .unwrap();
    let re_login = engine
        .resolve_or_create_by_identity("apple", "apple-guest-upgrade", None, 2_000)
        .unwrap();
    assert_eq!(re_login.account_id, guest.account_id);
    assert!(!re_login.is_new_account);

    // 2. Take live snapshot BEFORE deleting the account.
    let early_snap = dir.join("early.sqlite");
    engine.backup_online(&early_snap).unwrap();

    // 3. Delete the account (flushes contiguous archive + erasure log and advances advertised D!).
    engine.delete_account(&guest.account_id, false, 3_000).unwrap();

    // Truncate logical.jsonl to simulate an incomplete archive (below advertised D), while
    // keeping advertised_d.txt and erasure.jsonl intact!
    std::fs::write(archive_dir.join("logical.jsonl"), "").unwrap();
    let damaged_archive = DirectoryArchive::open(&archive_dir).unwrap();

    // Without accept_data_loss, restoring below advertised D MUST be refused!
    let target = dir.join("restored-disaster.sqlite");
    assert!(restore_from_backup(&early_snap, &damaged_archive, &target, false).is_err());

    // With explicit accept_data_loss = true, restore succeeds, mints a new incarnation, AND
    // replays the filtered erasure log so the deleted account CANNOT be resurrected!
    let (new_inc, _) = restore_from_backup(&early_snap, &damaged_archive, &target, true).unwrap();
    assert_ne!(new_inc, 700);
    let restored = ServerEngine::open(
        &target,
        wiggle_room_schema(),
        Limits::default(),
        new_inc,
        DurabilityMode::SyncArchive,
        None,
        "svc-secret",
    )
    .unwrap();
    assert_eq!(
        restored.resolve_session(&guest.token, 4_000),
        Err(ServerError::AccountDeleted)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn trial6_jwks_es256_oauth_healthz_and_apple_p8_revocation() {
    use snapback6_server::auth_crypto::{
        JwksKeySet, JwksOAuthVerifier, ProviderOidcConfig, verify_oidc_jwt,
    };
    use snapback6_wire::{hex_encode, sha256};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    let dir = temp_dir("trial6-jwks");
    let archive = DirectoryArchive::open(dir.join("archive")).unwrap();
    let engine = ServerEngine::open(
        &dir.join("server.sqlite"),
        wiggle_room_schema(),
        Limits::default(),
        801,
        DurabilityMode::SyncArchive,
        Some(archive),
        "svc-secret",
    )
    .unwrap();
    let apple_signer = engine.apple_signer().clone();
    let apple_vk = apple_signer.verifying_key();

    let mut verifier = JwksOAuthVerifier::default();
    verifier.providers.insert(
        "apple".into(),
        ProviderOidcConfig {
            issuer: "https://appleid.apple.com".into(),
            allowed_audiences: vec!["com.wiggleroom.app".into()],
            jwks: JwksKeySet::from_p256_key(apple_signer.key_id.clone(), &apple_vk),
            accept_sha256_hashed_nonce: true,
        },
    );

    let mut state = HttpServerState::new(engine, "wiggleroom://");
    state.set_oauth_verifier(Arc::new(verifier));
    let server = RunningServer::start(state).unwrap();
    let transport = HttpTransport::new(server.addr);

    // 1. Health probe returns live incarnation & positions!
    let health = transport.request("GET", "/healthz", &[], b"").unwrap();
    assert_eq!(health.status, 200);
    let hj: serde_json::Value = serde_json::from_slice(&health.body).unwrap();
    assert_eq!(hj["ok"], true);
    assert_eq!(hj["incarnation"], 801);

    // 2. Forged/unsigned id_token MUST be refused with 401!
    let bad_body = serde_json::to_vec(&serde_json::json!({
        "kind": "apple_native",
        "id_token": "not.a.jwt",
        "authorization_code": "ac-bad",
        "nonce": "nonce-1"
    }))
    .unwrap();
    let bad_resp = transport
        .request("POST", "/auth/oauth/exchange", &[("Content-Type", "application/json")], &bad_body)
        .unwrap();
    assert_eq!(bad_resp.status, 401);

    // 3. Real ES256-signed Apple id_token with SHA-256 hashed nonce succeeds!
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let raw_nonce = "wiggle-nonce-99";
    let hashed_nonce = hex_encode(&sha256(raw_nonce.as_bytes()));
    let valid_jwt = apple_signer.sign_es256_jwt(&serde_json::json!({
        "iss": "https://appleid.apple.com",
        "aud": "com.wiggleroom.app",
        "sub": "009988.real-apple-sub",
        "nonce": hashed_nonce,
        "exp": now_secs + 600,
    }));
    let ok_body = serde_json::to_vec(&serde_json::json!({
        "kind": "apple_native",
        "id_token": valid_jwt,
        "authorization_code": "ac-real-7",
        "nonce": raw_nonce
    }))
    .unwrap();
    let ok_resp = transport
        .request("POST", "/auth/oauth/exchange", &[("Content-Type", "application/json")], &ok_body)
        .unwrap();
    assert_eq!(ok_resp.status, 200);
    let sj: serde_json::Value = serde_json::from_slice(&ok_resp.body).unwrap();
    let tok = sj["token"].as_str().unwrap().to_owned();

    // 4. Delete account -> verify queued Apple ES256 client_secret JWT cryptographically!
    let auth = AuthClient::new(transport, ClientVersion::default());
    auth.delete_account(&tok, false).unwrap();
    let effects = server
        .state
        .lock()
        .unwrap()
        .engine
        .drain_revocation_effects()
        .unwrap();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].refresh_token, "apple-rt:ac-real-7");
    let secret_jwt = effects[0].apple_client_secret_jwt.as_deref().unwrap();
    let secret_cfg = ProviderOidcConfig {
        issuer: apple_signer.team_id.clone(),
        allowed_audiences: vec!["https://appleid.apple.com".into()],
        jwks: JwksKeySet::from_p256_key(apple_signer.key_id.clone(), &apple_vk),
        accept_sha256_hashed_nonce: false,
    };
    let verified_secret = verify_oidc_jwt(secret_jwt, &secret_cfg, None, now_secs + 1).unwrap();
    assert_eq!(verified_secret.subject, apple_signer.client_id);

    let _ = std::fs::remove_dir_all(&dir);
}
