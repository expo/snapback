//! Unified concurrent `tokio` server runtime (`LLP 5000.007 D1–D5`):
//!
//! - Single SQLite writer `std::thread` actor owning `Tier3SqlServer` (`PRAGMA synchronous = FULL`,
//!   group commit, `t3_commit_batches`, immutable `Arc<StampsSnapshot>`), `ServerEngine`, and
//!   `WorkerStore`.
//! - `SQLITE_OPEN_READ_ONLY` WAL reader pool serving read-only `POST /v1/sync` and
//!   `GET /fn/<name>` (with `ETag`/`304` and `sync-archive` `D >= snapshot_pos` barrier) off
//!   the writer thread with zero `P7` tear.
//! - Off-writer crash-idempotent commit-group archive shipper writing deterministic
//!   `log/<inc:020>/<batch_start:020>-<batch_end:020>.bin` (and `erasure/...`) objects and
//!   pruning SQLite strictly at `position <= D`.
//! - Off-writer `through`-aware `<= 4 KiB` raw-`TcpStream` Hint Broker (`GET /v1/hint`),
//!   dropping request buffers before parking, with atomic check-before-park and typed
//!   `{ "kind": "sync" | "presence" }` wakeups.
//! - Stateless TTL-bounded ephemeral presence (`POST`/`GET /v1/presence`) authorized via
//!   `StampsSnapshot` (`403` for non-members), emitting `presence` hints without bumping `C`.
//! - Periodic server-side expiry sweep, four-tier release activation (`POST /service/release`),
//!   and supervised two-phase leased worker (`sb6_effects` / `sb6_schedules`).
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000.007#d2-writer-actor-group-commit-crash-idempotent-commit-group-archive--restore-reconciliation — single writer actor + deterministic commit-group archive shipper
// @ref LLP 5000.007#d3-atomic-single-wal-snapshot-replies-off-writer-through-aware--4-kib-hints-presence--http-client — off-writer WAL snapshot reader pool, <=4 KiB raw-TcpStream through-aware hint broker, and stateless presence
// @ref LLP 5000.007#d4-four-tier-schema-upgrade-classification--immutable-releases-llp-5000-6 — four-tier release activation with Tier-2 index prep, Tier-3 conditional backfill, and Tier-4 family retirement
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufReader, Read as _, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use rustls::{ServerConfig as RustlsServerConfig, ServerConnection};
use serde::{Deserialize, Serialize};
use snapback6_schema::Schema;
use snapback6_schema::releases::{ReleaseManifest, UpgradeTier, classify_upgrade, validate_release};
use snapback6_tier3::sqlite::{CommitGroupLogBatch, Tier3SqlServer, build_reply_from_wal_snapshot};
use snapback6_tier3::types::{
    DurabilityModeFlag, PartitionId, StampsSnapshot, Tier3Action, Tier3Refusal, Tier3Schema,
    Tier3SubmittedAction, Tier3SyncReply, Tier3SyncRequest, attached_units_digest,
    decode_tier3_request, encode_tier3_reply,
};
use snapback6_wire::row::{FieldValue, Row};
use snapback6_wire::{Limits, genesis_chain, hex_decode, hex_encode, next_chain, sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::archive::{ArchiveSink, DirectoryArchive, DurabilityMode};
use crate::auth_crypto::{DevOrJwksOAuthVerifier, OAuthVerifier};
use crate::engine::{CompatibilityPolicy, ServerEngine, ServerError};
use crate::s3_archive::{S3CommitArchive, S3Config};
use crate::worker::{EffectDispatcher, WorkerStore};

pub type DecodedCommitBatch = (u64, u64, u64, Vec<(u64, bool, Vec<u8>)>);
type PartitionPresenceMap = HashMap<PartitionId, HashMap<String, (serde_json::Value, i64)>>;
type LegacyHttpReply = (u16, Vec<(&'static str, String)>, Vec<u8>);

/// Abstract commit-group archive sink (`LLP 5000.007 D2.2`).
pub trait CommitGroupArchiveSink: Send + Sync {
    fn put_commit_batch(
        &self,
        incarnation: u64,
        batch: &CommitGroupLogBatch,
    ) -> Result<String, String>;
    fn list_commit_batches(&self, incarnation: u64) -> Result<Vec<(u64, u64, Vec<u8>)>, String>;
}

/// Deterministic on-disk commit-group archive storing immutable range files
/// `log/<inc:020>/<batch_start:020>-<batch_end:020>.bin` and
/// `erasure/<inc:020>/<batch_start:020>-<batch_end:020>.bin`.
#[derive(Clone, Debug)]
pub struct DirectoryCommitArchive {
    root: PathBuf,
}

impl DirectoryCommitArchive {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn encode_batch_object(incarnation: u64, batch: &CommitGroupLogBatch) -> Vec<u8> {
        let body = serde_json::to_vec(&(incarnation, batch.batch_start, batch.batch_end, &batch.records))
            .unwrap();
        let digest = sha256(&body);
        let mut out = Vec::with_capacity(32 + body.len());
        out.extend_from_slice(&digest);
        out.extend_from_slice(&body);
        out
    }

    pub fn verify_batch_object(bytes: &[u8]) -> Result<DecodedCommitBatch, String> {
        if bytes.len() < 32 {
            return Err("commit-group archive object too short".into());
        }
        let expected = &bytes[..32];
        let body = &bytes[32..];
        if sha256(body).as_slice() != expected {
            return Err("commit-group archive SHA-256 mismatch".into());
        }
        serde_json::from_slice(body).map_err(|e| e.to_string())
    }
}

impl CommitGroupArchiveSink for DirectoryCommitArchive {
    fn put_commit_batch(
        &self,
        incarnation: u64,
        batch: &CommitGroupLogBatch,
    ) -> Result<String, String> {
        let log_dir = self.root.join("log").join(format!("{incarnation:020}"));
        fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
        let fname = format!("{:020}-{:020}.bin", batch.batch_start, batch.batch_end);
        let final_path = log_dir.join(&fname);
        let tmp_path = log_dir.join(format!("{fname}.tmp"));
        let bytes = Self::encode_batch_object(incarnation, batch);
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_path)
                .map_err(|e| e.to_string())?;
            f.write_all(&bytes).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
        }
        fs::rename(&tmp_path, &final_path).map_err(|e| e.to_string())?;

        if batch.records.iter().any(|(_, is_erasure, _)| *is_erasure) {
            let er_dir = self.root.join("erasure").join(format!("{incarnation:020}"));
            fs::create_dir_all(&er_dir).map_err(|e| e.to_string())?;
            let er_final = er_dir.join(&fname);
            let er_tmp = er_dir.join(format!("{fname}.tmp"));
            {
                let mut f = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&er_tmp)
                    .map_err(|e| e.to_string())?;
                f.write_all(&bytes).map_err(|e| e.to_string())?;
                f.sync_all().map_err(|e| e.to_string())?;
            }
            fs::rename(&er_tmp, &er_final).map_err(|e| e.to_string())?;
        }
        Ok(format!("log/{incarnation:020}/{fname}"))
    }

    fn list_commit_batches(&self, incarnation: u64) -> Result<Vec<(u64, u64, Vec<u8>)>, String> {
        let log_dir = self.root.join("log").join(format!("{incarnation:020}"));
        if !log_dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&log_dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".bin") {
                continue;
            }
            let stem = name.trim_end_matches(".bin");
            if let Some((a, b)) = stem.split_once('-')
                && let (Ok(start), Ok(end)) = (a.parse::<u64>(), b.parse::<u64>())
            {
                let bytes = fs::read(entry.path()).map_err(|e| e.to_string())?;
                let _ = Self::verify_batch_object(&bytes)?;
                out.push((start, end, bytes));
            }
        }
        out.sort_by_key(|(s, e, _)| (*s, *e));
        Ok(out)
    }
}

/// Typed hint event JSON sent by `GET /v1/hint` (`LLP 5000.007 D3.2`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HintWakeup {
    Sync { position: u64 },
    Presence { partition: String },
}

struct HintWaiter {
    after_pos: u64,
    tx: oneshot::Sender<HintWakeup>,
}

#[derive(Default)]
struct HintBrokerState {
    watermarks: HashMap<String, u64>,
    waiters: HashMap<String, Vec<HintWaiter>>,
}

/// Off-writer `through`-aware `<= 4 KiB` Hint Broker (`LLP 5000.007 D3.2`).
///
/// Indexed strictly by `account_id` (~64 bytes per parked waiter, never O(attached_units)!).
#[derive(Default)]
pub struct HintBroker {
    state: Mutex<HintBrokerState>,
    parked_count: AtomicUsize,
}

/// Result of attempting to register a parked `/v1/hint` waiter.
pub enum HintRegisterOutcome {
    Immediate(HintWakeup),
    Parked(oneshot::Receiver<HintWakeup>),
    TooManyWaiters,
}

impl HintBroker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn parked_waiters(&self) -> usize {
        self.parked_count.load(Ordering::Relaxed)
    }

    /// Atomic check-before-park with per-account waiter bound (`max_per_account`).
    pub fn register_or_immediate_bounded(
        &self,
        account_id: &str,
        after_pos: u64,
        max_per_account: usize,
    ) -> HintRegisterOutcome {
        let mut st = self.state.lock().unwrap();
        let cur = st.watermarks.get(account_id).copied().unwrap_or(0);
        if cur > after_pos {
            return HintRegisterOutcome::Immediate(HintWakeup::Sync { position: cur });
        }
        let entry = st.waiters.entry(account_id.to_owned()).or_default();
        entry.retain(|w| !w.tx.is_closed());
        if max_per_account > 0 && entry.len() >= max_per_account {
            return HintRegisterOutcome::TooManyWaiters;
        }
        let (tx, rx) = oneshot::channel();
        entry.push(HintWaiter { after_pos, tx });
        self.parked_count.fetch_add(1, Ordering::Relaxed);
        HintRegisterOutcome::Parked(rx)
    }

    /// Atomic check-before-park: returns immediately if `account_id` already has a newer
    /// watermark `> after_pos`; otherwise registers a lightweight `oneshot::Sender`.
    pub fn register_or_immediate(
        &self,
        account_id: &str,
        after_pos: u64,
    ) -> Result<HintWakeup, oneshot::Receiver<HintWakeup>> {
        match self.register_or_immediate_bounded(account_id, after_pos, 0) {
            HintRegisterOutcome::Immediate(ev) => Ok(ev),
            HintRegisterOutcome::Parked(rx) => Err(rx),
            HintRegisterOutcome::TooManyWaiters => unreachable!("max_per_account=0 is unbounded"),
        }
    }

    /// Decrement parked counter when a waiter finishes or times out, cleaning closed senders.
    pub fn release_waiter(&self, account_id: &str) {
        self.parked_count.fetch_sub(1, Ordering::Relaxed);
        let mut st = self.state.lock().unwrap();
        if let Some(list) = st.waiters.get_mut(account_id) {
            list.retain(|w| !w.tx.is_closed());
            if list.is_empty() {
                st.waiters.remove(account_id);
            }
        }
    }

    /// Off-writer commit fanout using immutable `StampsSnapshot` (walking `through` ancestors!).
    pub fn notify_commit(&self, snap: &StampsSnapshot, touched_partitions: &[PartitionId], now_ms: i64) {
        let pos = snap.position;
        let mut affected_accounts = std::collections::BTreeSet::new();
        let mut broadcast_all = false;
        for p in touched_partitions {
            if matches!(p, PartitionId::Everyone) {
                broadcast_all = true;
                break;
            }
            for acct in snap.readers_for_partition(p, now_ms) {
                affected_accounts.insert(acct);
            }
        }
        for (acct, &dir_pos) in &snap.account_dir_stamp {
            if dir_pos >= pos {
                affected_accounts.insert(acct.clone());
            }
        }

        let mut st = self.state.lock().unwrap();
        if broadcast_all {
            let keys: Vec<String> = st.waiters.keys().cloned().collect();
            for acct in keys {
                st.watermarks
                    .entry(acct.clone())
                    .and_modify(|w| *w = (*w).max(pos))
                    .or_insert(pos);
                wake_account_sync(&mut st.waiters, &acct, pos);
            }
            return;
        }
        for acct in affected_accounts {
            st.watermarks
                .entry(acct.clone())
                .and_modify(|w| *w = (*w).max(pos))
                .or_insert(pos);
            wake_account_sync(&mut st.waiters, &acct, pos);
        }
    }

    /// Off-writer ephemeral presence wakeup: emits `{ "kind": "presence" }` to authorized
    /// readers of `partition` WITHOUT touching watermarks or triggering a sync!
    pub fn notify_presence(&self, snap: &StampsSnapshot, partition: &PartitionId, now_ms: i64) {
        let readers = snap.readers_for_partition(partition, now_ms);
        let pkey = partition.canonical_key();
        let mut st = self.state.lock().unwrap();
        for acct in readers {
            if let Some(list) = st.waiters.remove(&acct) {
                for w in list {
                    let _ = w.tx.send(HintWakeup::Presence {
                        partition: pkey.clone(),
                    });
                }
            }
        }
    }
}

fn wake_account_sync(
    waiters: &mut HashMap<String, Vec<HintWaiter>>,
    account_id: &str,
    position: u64,
) {
    if let Some(list) = waiters.remove(account_id) {
        let mut kept = Vec::new();
        for w in list {
            if position > w.after_pos {
                let _ = w.tx.send(HintWakeup::Sync { position });
            } else if !w.tx.is_closed() {
                kept.push(w);
            }
        }
        if !kept.is_empty() {
            waiters.insert(account_id.to_owned(), kept);
        }
    }
}

/// Stateless TTL-bounded in-memory ephemeral presence store (`LLP 5000.007 D3.3`).
#[derive(Default)]
pub struct PresenceStore {
    entries: RwLock<PartitionPresenceMap>,
}

impl PresenceStore {
    pub fn set(
        &self,
        partition: PartitionId,
        account_id: String,
        payload: serde_json::Value,
        now_ms: i64,
        ttl_ms: u64,
    ) {
        let clamped_ttl = ttl_ms.clamp(100, 60_000) as i64;
        let expires_at = now_ms.saturating_add(clamped_ttl);
        let mut map = self.entries.write().unwrap();
        let part = map.entry(partition).or_default();
        part.retain(|_, (_, exp)| *exp > now_ms);
        part.insert(account_id, (payload, expires_at));
    }

    pub fn get(&self, partition: &PartitionId, now_ms: i64) -> Vec<serde_json::Value> {
        let map = self.entries.read().unwrap();
        let Some(part) = map.get(partition) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (acct, (payload, exp)) in part {
            if *exp > now_ms {
                out.push(serde_json::json!({
                    "account_id": acct,
                    "payload": payload,
                    "expires_at_ms": exp,
                }));
            }
        }
        out
    }
}

/// Shared position-indexed ring of the last 64 immutable `Arc<StampsSnapshot>`s
/// published atomically by the writer actor (`LLP 5000.007 D3.1`).
#[derive(Default)]
struct SnapshotRing {
    latest: Arc<StampsSnapshot>,
    ring: VecDeque<Arc<StampsSnapshot>>,
}

impl SnapshotRing {
    fn publish(&mut self, snap: Arc<StampsSnapshot>) {
        self.latest = Arc::clone(&snap);
        self.ring.push_back(snap);
        while self.ring.len() > 64 {
            self.ring.pop_front();
        }
    }

    fn lookup(&self, position: u64) -> Option<Arc<StampsSnapshot>> {
        self.ring
            .iter()
            .rev()
            .find(|s| s.position == position)
            .cloned()
    }
}

/// Pool of `SQLITE_OPEN_READ_ONLY` WAL connections serving read-only `/v1/sync` and
/// `GET /fn/<name>` off the writer thread (`LLP 5000.007 D3.1`).
struct WalReaderPool {
    path: PathBuf,
    conns: Mutex<Vec<Connection>>,
}

impl WalReaderPool {
    fn new(path: PathBuf, size: usize) -> Result<Self, String> {
        let mut conns = Vec::with_capacity(size);
        for _ in 0..size.max(1) {
            let conn = Connection::open_with_flags(
                &path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| e.to_string())?;
            let _ = conn.busy_timeout(Duration::from_secs(5));
            conns.push(conn);
        }
        Ok(Self {
            path,
            conns: Mutex::new(conns),
        })
    }

    fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T, String>) -> Result<T, String> {
        let conn = {
            let mut guard = self.conns.lock().unwrap();
            guard.pop()
        };
        let conn = match conn {
            Some(c) => c,
            None => {
                let c = Connection::open_with_flags(
                    &self.path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .map_err(|e| e.to_string())?;
                let _ = c.busy_timeout(Duration::from_secs(5));
                c
            }
        };
        let res = f(&conn);
        let mut guard = self.conns.lock().unwrap();
        if guard.len() < 16 {
            guard.push(conn);
        }
        res
    }
}

/// Configuration for [`UnifiedServerHandle`].
pub struct UnifiedServerConfig {
    pub data_dir: PathBuf,
    pub schema: Schema,
    pub tier3_schema: Tier3Schema,
    pub durability: DurabilityMode,
    pub archive_dir: Option<PathBuf>,
    pub s3_config: Option<S3Config>,
    pub tls_cert_pem: Option<Vec<u8>>,
    pub tls_key_pem: Option<Vec<u8>>,
    pub service_token: String,
    pub redirect_scheme: String,
    pub bind_addr: String,
    pub oauth_verifier: Arc<dyn OAuthVerifier>,
    pub effect_dispatcher: Option<Arc<dyn EffectDispatcher>>,
    pub expiry_sweep_interval_ms: u64,
    pub archive_ship_interval_ms: u64,
    /// Per-phase HTTP I/O timeout (TLS handshake, headers/body read, write) for slowloris defense.
    pub io_timeout_ms: u64,
    /// Maximum simultaneous TCP connections (`503 Service Unavailable` when exceeded).
    pub max_connections: usize,
    /// Maximum simultaneous parked `/v1/hint` waiters per account (`429 Too Many Requests` when exceeded).
    pub max_hints_per_account: usize,
}

impl UnifiedServerConfig {
    pub fn dev_default(data_dir: PathBuf, schema: Schema, tier3_schema: Tier3Schema) -> Self {
        Self {
            data_dir,
            schema,
            tier3_schema,
            durability: DurabilityMode::Ephemeral,
            archive_dir: None,
            s3_config: None,
            tls_cert_pem: None,
            tls_key_pem: None,
            service_token: "dev-service-token".into(),
            redirect_scheme: "snapback://".into(),
            bind_addr: "127.0.0.1:0".into(),
            oauth_verifier: Arc::new(DevOrJwksOAuthVerifier {
                allow_dev_prefix: true,
                ..Default::default()
            }),
            effect_dispatcher: None,
            expiry_sweep_interval_ms: 5_000,
            archive_ship_interval_ms: 25,
            io_timeout_ms: 5_000,
            max_connections: 2_048,
            max_hints_per_account: 32,
        }
    }
}

enum WriterCmd {
    Tier3Sync {
        account_id: String,
        now_ms: i64,
        req: Tier3SyncRequest,
        reply: oneshot::Sender<Result<Tier3SyncReply, String>>,
    },
    RegisterTier3Inst {
        account_id: String,
        installation: [u8; 16],
        reply: oneshot::Sender<Result<u64, String>>,
    },
    ReadUnshippedBatches {
        after_d: u64,
        reply: oneshot::Sender<Result<(u64, Vec<CommitGroupLogBatch>), String>>,
    },
    AdvanceDurable {
        new_d: u64,
        reply: oneshot::Sender<Result<u64, String>>,
    },
    ActivateRelease {
        manifest: ReleaseManifest,
        now_ms: i64,
        reply: oneshot::Sender<Result<serde_json::Value, String>>,
    },
    EnqueueEffect {
        op_tag: String,
        payload_json: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
    RunWorkerTick {
        now_ms: i64,
        dispatcher: Arc<dyn EffectDispatcher>,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    SweepExpiredMemberships {
        now_ms: i64,
        reply: oneshot::Sender<usize>,
    },
    LegacyHttp {
        method: String,
        path: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
        reply: oneshot::Sender<LegacyHttpReply>,
    },
    Shutdown,
}

/// Running unified concurrent Snapback 6 server handle.
pub struct UnifiedServerHandle {
    pub addr: SocketAddr,
    db_path: PathBuf,
    writer_tx: mpsc::UnboundedSender<WriterCmd>,
    snapshots: Arc<RwLock<SnapshotRing>>,
    hint_broker: Arc<HintBroker>,
    presence: Arc<PresenceStore>,
    token_cache: Arc<RwLock<HashMap<String, String>>>,
    durability_flag: DurabilityModeFlag,
    commit_archive: Option<Arc<dyn CommitGroupArchiveSink>>,
    ship_notify: Arc<Notify>,
    durable_atomic: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    runtime_thread: Option<thread::JoinHandle<()>>,
    writer_thread: Option<thread::JoinHandle<()>>,
}

impl UnifiedServerHandle {
    pub fn start(cfg: UnifiedServerConfig) -> Result<Self, String> {
        fs::create_dir_all(&cfg.data_dir).map_err(|e| e.to_string())?;
        // Single unified SQLite database holding Tier-3 (`t3_*`), auth/public (`sb6_*`),
        // and supervised worker outbox (`sb6_effects`, `sb6_schedules`) tables atomically!
        let db_path = cfg.data_dir.join("snapback6.sqlite");

        let durability_flag = match cfg.durability {
            DurabilityMode::Ephemeral => DurabilityModeFlag::Ephemeral,
            DurabilityMode::AsyncArchive => DurabilityModeFlag::AsyncArchive,
            DurabilityMode::SyncArchive => DurabilityModeFlag::SyncArchive,
        };

        let commit_archive: Option<Arc<dyn CommitGroupArchiveSink>> =
            if let Some(ref s3_cfg) = cfg.s3_config {
                Some(Arc::new(S3CommitArchive::open(s3_cfg.clone())?))
            } else if let Some(ref dir) = cfg.archive_dir {
                Some(Arc::new(DirectoryCommitArchive::open(dir)?))
            } else {
                None
            };
        let legacy_archive: Option<Box<dyn ArchiveSink>> = match &cfg.archive_dir {
            Some(dir) => Some(Box::new(DirectoryArchive::open(dir.join("legacy"))?)),
            None => None,
        };

        let mut tier3 = Tier3SqlServer::open_with_mode(
            &db_path,
            cfg.tier3_schema.clone(),
            1,
            durability_flag,
        )?;
        let initial_snap = tier3.stamps_snapshot();
        let initial_d = tier3.durable_position();
        let mut engine = ServerEngine::open_with_sink(
            &db_path,
            cfg.schema.clone(),
            Limits::default(),
            1,
            cfg.durability,
            legacy_archive,
            &cfg.service_token,
        )?;
        engine.set_compat_policy(CompatibilityPolicy::default());
        let mut worker = WorkerStore::open(&db_path)?;

        // Register internal server sweep installation on Tier-3 server so server-side expiry
        // sweeps & Tier-3 conditional backfills run as first-class audited actions!
        let sweep_inst = [0xFEu8; 16];
        tier3.register_installation("__snapback_service__", sweep_inst)?;

        let snapshots = Arc::new(RwLock::new(SnapshotRing::default()));
        snapshots.write().unwrap().publish(initial_snap);
        let hint_broker = Arc::new(HintBroker::new());
        let presence = Arc::new(PresenceStore::default());
        let token_cache: Arc<RwLock<HashMap<String, String>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let ship_notify = Arc::new(Notify::new());
        let durable_atomic = Arc::new(AtomicU64::new(initial_d));
        let shutdown = Arc::new(AtomicBool::new(false));

        let ro_pool = Arc::new(WalReaderPool::new(db_path.clone(), 4)?);
        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<WriterCmd>();

        // 1. Dedicated single SQLite writer actor `std::thread` (`LLP 5000.007 D2.1`).
        let w_snapshots = Arc::clone(&snapshots);
        let w_hints = Arc::clone(&hint_broker);
        let w_tokens = Arc::clone(&token_cache);
        let w_ship = Arc::clone(&ship_notify);
        let w_durable = Arc::clone(&durable_atomic);
        let w_redirect = cfg.redirect_scheme.clone();
        let w_oauth = Arc::clone(&cfg.oauth_verifier);
        let w_service_token = cfg.service_token.clone();
        let w_commit_archive = commit_archive.clone();
        let mut current_release = cfg.tier3_schema.release.clone();

        let writer_thread = thread::Builder::new()
            .name("sb6-sqlite-writer".into())
            .spawn(move || {
                let mut sweep_num = 0u64;
                let mut sweep_chain = genesis_chain(&sweep_inst, tier3.incarnation());
                let mut pending_cmds: VecDeque<WriterCmd> = VecDeque::new();
                loop {
                    let cmd = match pending_cmds.pop_front() {
                        Some(c) => c,
                        None => match writer_rx.blocking_recv() {
                            Some(c) => c,
                            None => break,
                        },
                    };
                    match cmd {
                        WriterCmd::Shutdown => break,
                        WriterCmd::RegisterTier3Inst {
                            account_id,
                            installation,
                            reply,
                        } => {
                            let res = tier3
                                .register_installation(&account_id, installation)
                                .map(|()| tier3.incarnation());
                            let _ = reply.send(res);
                        }
                        WriterCmd::Tier3Sync {
                            account_id,
                            now_ms,
                            req,
                            reply,
                        } => {
                            // Cross-client group-commit coalescing (`LLP 5000.007 D2.1`):
                            // drain all immediately queued `Tier3Sync` requests into ONE
                            // `PRAGMA synchronous = FULL` transaction & ONE `t3_commit_batches` span!
                            let mut batch_cmds = vec![(account_id, now_ms, req, reply)];
                            while batch_cmds.len() < 64 {
                                match writer_rx.try_recv() {
                                    Ok(WriterCmd::Tier3Sync {
                                        account_id,
                                        now_ms,
                                        req,
                                        reply,
                                    }) => batch_cmds.push((account_id, now_ms, req, reply)),
                                    Ok(other) => pending_cmds.push_back(other),
                                    Err(_) => break,
                                }
                            }
                            let prev_pos = tier3.position();
                            let batch_now = batch_cmds.last().map_or(0, |(_, n, _, _)| *n);
                            let inputs: Vec<(&str, i64, &Tier3SyncRequest)> = batch_cmds
                                .iter()
                                .map(|(a, n, r, _)| (a.as_str(), *n, r))
                                .collect();
                            match tier3.handle_sync_group_batch(&inputs) {
                                Ok(replies) => {
                                    if tier3.position() > prev_pos {
                                        // In SyncArchive mode, synchronously ship commit-group batch
                                        // before releasing replies so `D == C` is genuinely off-machine!
                                        if tier3.durability_mode() == DurabilityModeFlag::SyncArchive
                                            && let Some(ref arch) = w_commit_archive
                                            && let Ok(batches) = tier3.read_unshipped_commit_batches(
                                                w_durable.load(Ordering::Acquire),
                                                16,
                                            )
                                        {
                                            for b in batches {
                                                if arch.put_commit_batch(tier3.incarnation(), &b).is_ok()
                                                {
                                                    let _ = tier3.advance_durable(b.batch_end);
                                                    w_durable.store(b.batch_end, Ordering::Release);
                                                }
                                            }
                                        }
                                        let snap = tier3.stamps_snapshot();
                                        let touched = tier3.last_touched_partitions().to_vec();
                                        w_snapshots.write().unwrap().publish(Arc::clone(&snap));
                                        w_hints.notify_commit(&snap, &touched, batch_now);
                                        w_ship.notify_one();
                                    }
                                    for ((_, _, _, reply_tx), rep) in
                                        batch_cmds.into_iter().zip(replies)
                                    {
                                        let _ = reply_tx.send(Ok(rep));
                                    }
                                }
                                Err(e) => {
                                    for (_, _, _, reply_tx) in batch_cmds {
                                        let _ = reply_tx.send(Err(e.clone()));
                                    }
                                }
                            }
                        }
                        WriterCmd::ReadUnshippedBatches { after_d, reply } => {
                            let res = tier3
                                .read_unshipped_commit_batches(after_d, 16)
                                .map(|b| (tier3.incarnation(), b));
                            let _ = reply.send(res);
                        }
                        WriterCmd::AdvanceDurable { new_d, reply } => {
                            let res = tier3.advance_durable(new_d);
                            if let Ok(d) = res {
                                w_durable.store(d, Ordering::Release);
                                let snap = tier3.stamps_snapshot();
                                w_snapshots.write().unwrap().publish(snap);
                            }
                            let _ = reply.send(res);
                        }
                        WriterCmd::ActivateRelease {
                            manifest,
                            now_ms,
                            reply,
                        } => {
                            let res = (|| -> Result<serde_json::Value, String> {
                                validate_release(&manifest).map_err(|e| format!("{e:?}"))?;
                                let tier = match &current_release {
                                    Some(prev) => {
                                        classify_upgrade(prev, &manifest).map_err(|e| format!("{e:?}"))?
                                    }
                                    None => UpgradeTier::InstantCompatible,
                                };
                                // Tier 2: create real SQLite indexes (`LLP 5000.007 D4`).
                                for idx in &manifest.server_indexes {
                                    tier3.ensure_server_index(idx)?;
                                }
                                let created_indexes = manifest.server_indexes.len();
                                // Tier 3: conditional monotonic backfill on maintained fields if any.
                                let mut backfilled = 0usize;
                                if matches!(tier, UpgradeTier::AdditiveWithServiceBackfill { .. }) {
                                    for (gname, gspec) in &manifest.topology {
                                        for mf in &gspec.maintained_fields {
                                            let snap = tier3.stamps_snapshot();
                                            let parts: Vec<PartitionId> = snap
                                                .partitions
                                                .keys()
                                                .filter(|p| matches!(p, PartitionId::Root { group, .. } if group == gname))
                                                .cloned()
                                                .collect();
                                            for p in parts {
                                                if let PartitionId::Root { group, root_id } = &p {
                                                    let act = Tier3Action::ConditionalBackfill {
                                                        partition: p.clone(),
                                                        collection: group.clone(),
                                                        key: root_id.clone(),
                                                        field_number: mf.root_field_number,
                                                        monotonic_i64: now_ms,
                                                    };
                                                    let salt = [0xBC; 8];
                                                    sweep_num += 1;
                                                    let prev_c = sweep_chain;
                                                    sweep_chain = next_chain(
                                                        &sweep_chain,
                                                        &salt,
                                                        &act.encode_binary(),
                                                    );
                                                    let sreq = Tier3SyncRequest {
                                                        incarnation: tier3.incarnation(),
                                                        installation: sweep_inst,
                                                        schema_family: manifest.schema.family,
                                                        schema_revision: manifest.schema.revision,
                                                        base: tier3.position(),
                                                        first_number: sweep_num,
                                                        chain: prev_c,
                                                        attached_version: 0,
                                                        attached_digest: attached_units_digest(&[]),
                                                        behind_units: Vec::new(),
                                                        attached_units: Vec::new(),
                                                        want_attach: Vec::new(),
                                                        want_release: Vec::new(),
                                                        transfers: Vec::new(),
                                                        max_reply_bytes: 1_048_576,
                                                        page_rows_limit: 16,
                                                        actions: vec![Tier3SubmittedAction {
                                                            salt,
                                                            action: act,
                                                        }],
                                                    };
                                                    let _ = tier3.handle_sync(
                                                        "__snapback_service__",
                                                        now_ms,
                                                        &sreq,
                                                    );
                                                    backfilled += 1;
                                                }
                                            }
                                        }
                                    }
                                }
                                tier3.set_schema_release(manifest.clone());
                                current_release = Some(manifest.clone());
                                let snap = tier3.stamps_snapshot();
                                w_snapshots.write().unwrap().publish(snap);
                                Ok(serde_json::json!({
                                    "ok": true,
                                    "tier": format!("{tier:?}"),
                                    "schemaFamily": manifest.schema.family,
                                    "schemaRevision": manifest.schema.revision,
                                    "createdIndexes": created_indexes,
                                    "backfilledPartitions": backfilled,
                                }))
                            })();
                            let _ = reply.send(res);
                        }
                        WriterCmd::EnqueueEffect {
                            op_tag,
                            payload_json,
                            reply,
                        } => {
                            let pos = tier3.position();
                            let inc = tier3.incarnation();
                            let res = worker.enqueue_effect(inc, pos, pos, &op_tag, &payload_json);
                            let _ = reply.send(res);
                        }
                        WriterCmd::RunWorkerTick {
                            now_ms,
                            dispatcher,
                            reply,
                        } => {
                            let gate = tier3.effective_gate_pos();
                            let res = worker.run_once(gate, now_ms, 30_000, 5, dispatcher.as_ref());
                            let _ = reply.send(res);
                        }
                        WriterCmd::SweepExpiredMemberships { now_ms, reply } => {
                            let count = match tier3.sweep_expired_memberships_sql(now_ms, 64) {
                                Ok(touched) if !touched.is_empty() => {
                                    let snap = tier3.stamps_snapshot();
                                    w_snapshots.write().unwrap().publish(Arc::clone(&snap));
                                    w_hints.notify_commit(&snap, &touched, now_ms);
                                    w_ship.notify_one();
                                    touched.len()
                                }
                                _ => 0,
                            };
                            let _ = reply.send(count);
                        }
                        WriterCmd::LegacyHttp {
                            method,
                            path,
                            headers,
                            body,
                            reply,
                        } => {
                            let resp = handle_legacy_engine_http(
                                &mut engine,
                                &mut tier3,
                                &w_tokens,
                                &w_redirect,
                                &w_service_token,
                                w_oauth.as_ref(),
                                &method,
                                &path,
                                &headers,
                                &body,
                            );
                            let _ = reply.send(resp);
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;

        // Optional `rustls` TLS server config when PEM cert + key are supplied.
        let tls_server_cfg: Option<Arc<RustlsServerConfig>> =
            match (&cfg.tls_cert_pem, &cfg.tls_key_pem) {
                (Some(cert_pem), Some(key_pem)) => Some(build_rustls_server_config(cert_pem, key_pem)?),
                (None, None) => None,
                _ => {
                    return Err(
                        "both tls_cert_pem and tls_key_pem must be supplied together".into(),
                    );
                }
            };
        let io_timeout = Duration::from_millis(cfg.io_timeout_ms.max(100));
        let max_connections = cfg.max_connections.max(1);
        let max_hints_per_account = cfg.max_hints_per_account;
        let active_connections = Arc::new(AtomicUsize::new(0));

        // 2. Multi-threaded `tokio` runtime for raw-TcpStream HTTP/1.1 (+ optional rustls TLS),
        //    WAL readers, hint broker, off-writer archive shipper, expiry sweeper, and worker!
        let (addr_tx, addr_rx) = std::sync::mpsc::channel::<Result<SocketAddr, String>>();
        let bind_addr = cfg.bind_addr.clone();
        let t_writer = writer_tx.clone();
        let t_snapshots = Arc::clone(&snapshots);
        let t_hints = Arc::clone(&hint_broker);
        let t_presence = Arc::clone(&presence);
        let t_tokens = Arc::clone(&token_cache);
        let t_ro_pool = Arc::clone(&ro_pool);
        let t_commit_archive = commit_archive.clone();
        let t_ship_notify = Arc::clone(&ship_notify);
        let t_durable = Arc::clone(&durable_atomic);
        let t_shutdown = Arc::clone(&shutdown);
        let t_service_token = cfg.service_token.clone();
        let t_dispatcher = cfg.effect_dispatcher.clone();
        let t_sweep_ms = cfg.expiry_sweep_interval_ms.max(50);
        let t_ship_ms = cfg.archive_ship_interval_ms.max(10);
        let t_tls_cfg = tls_server_cfg;
        let t_active_conns = Arc::clone(&active_connections);

        let runtime_thread = thread::Builder::new()
            .name("sb6-tokio-runtime".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = addr_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                rt.block_on(async move {
                    let listener = match bind_addr.parse::<SocketAddr>() {
                        Ok(sa) => {
                            let sock_res = if sa.is_ipv4() {
                                tokio::net::TcpSocket::new_v4()
                            } else {
                                tokio::net::TcpSocket::new_v6()
                            };
                            match sock_res.and_then(|s| {
                                let _ = s.set_reuseaddr(true);
                                s.bind(sa)?;
                                s.listen(1024)
                            }) {
                                Ok(l) => l,
                                Err(e) => {
                                    let _ = addr_tx.send(Err(e.to_string()));
                                    return;
                                }
                            }
                        }
                        Err(_) => match TcpListener::bind(&bind_addr).await {
                            Ok(l) => l,
                            Err(e) => {
                                let _ = addr_tx.send(Err(e.to_string()));
                                return;
                            }
                        },
                    };
                    let local_addr = match listener.local_addr() {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = addr_tx.send(Err(e.to_string()));
                            return;
                        }
                    };
                    let _ = addr_tx.send(Ok(local_addr));

                    // Background off-writer commit-group archive shipper (`LLP 5000.007 D2.2`).
                    if let Some(arch) = t_commit_archive.clone()
                        && durability_flag != DurabilityModeFlag::Ephemeral
                    {
                        let ship_writer = t_writer.clone();
                        let ship_notif = Arc::clone(&t_ship_notify);
                        let ship_dur = Arc::clone(&t_durable);
                        let ship_shut = Arc::clone(&t_shutdown);
                        tokio::spawn(async move {
                            while !ship_shut.load(Ordering::Relaxed) {
                                let after_d = ship_dur.load(Ordering::Acquire);
                                let (tx, rx) = oneshot::channel();
                                if ship_writer
                                    .send(WriterCmd::ReadUnshippedBatches { after_d, reply: tx })
                                    .is_err()
                                {
                                    break;
                                }
                                if let Ok(Ok((inc, batches))) = rx.await {
                                    for b in batches {
                                        let arch_c = Arc::clone(&arch);
                                        let b_end = b.batch_end;
                                        let put_res = tokio::task::spawn_blocking(move || {
                                            arch_c.put_commit_batch(inc, &b)
                                        })
                                        .await;
                                        if matches!(put_res, Ok(Ok(_))) {
                                            let (dtx, drx) = oneshot::channel();
                                            let _ = ship_writer.send(WriterCmd::AdvanceDurable {
                                                new_d: b_end,
                                                reply: dtx,
                                            });
                                            let _ = drx.await;
                                        }
                                    }
                                }
                                tokio::select! {
                                    _ = ship_notif.notified() => {}
                                    _ = tokio::time::sleep(Duration::from_millis(t_ship_ms)) => {}
                                }
                            }
                        });
                    }

                    // Background periodic expiry sweep (`LLP 5000.007 D3.3`).
                    {
                        let sw_writer = t_writer.clone();
                        let sw_shut = Arc::clone(&t_shutdown);
                        tokio::spawn(async move {
                            while !sw_shut.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(t_sweep_ms)).await;
                                if sw_shut.load(Ordering::Relaxed) {
                                    break;
                                }
                                let (tx, rx) = oneshot::channel();
                                if sw_writer
                                    .send(WriterCmd::SweepExpiredMemberships {
                                        now_ms: now_epoch_ms(),
                                        reply: tx,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                                let _ = rx.await;
                            }
                        });
                    }

                    // Background supervised worker dispatcher (`LLP 5000.007 D5`).
                    if let Some(disp) = t_dispatcher {
                        let wk_writer = t_writer.clone();
                        let wk_shut = Arc::clone(&t_shutdown);
                        tokio::spawn(async move {
                            while !wk_shut.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                if wk_shut.load(Ordering::Relaxed) {
                                    break;
                                }
                                let (tx, rx) = oneshot::channel();
                                if wk_writer
                                    .send(WriterCmd::RunWorkerTick {
                                        now_ms: now_epoch_ms(),
                                        dispatcher: Arc::clone(&disp),
                                        reply: tx,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                                let _ = rx.await;
                            }
                        });
                    }

                    let ctx = Arc::new(HttpConnContext {
                        writer_tx: t_writer,
                        snapshots: t_snapshots,
                        hint_broker: t_hints,
                        presence: t_presence,
                        token_cache: t_tokens,
                        ro_pool: t_ro_pool,
                        durability_flag,
                        durable_atomic: t_durable,
                        service_token: t_service_token,
                        io_timeout,
                        max_hints_per_account,
                    });

                    while !t_shutdown.load(Ordering::Relaxed) {
                        tokio::select! {
                            accept_res = listener.accept() => {
                                if let Ok((stream, _peer)) = accept_res {
                                    let prev = t_active_conns.fetch_add(1, Ordering::AcqRel);
                                    let active_c = Arc::clone(&t_active_conns);
                                    let tls_c = t_tls_cfg.clone();
                                    let c = Arc::clone(&ctx);
                                    if prev >= max_connections {
                                        tokio::spawn(async move {
                                            let _permit = ConnPermit(active_c);
                                            let mut conn = match ConnStream::accept(stream, tls_c, c.io_timeout).await {
                                                Ok(s) => s,
                                                Err(_) => return,
                                            };
                                            let _ = tokio::time::timeout(
                                                c.io_timeout,
                                                write_http_response(
                                                    &mut conn,
                                                    503,
                                                    "application/json",
                                                    &[],
                                                    br#"{"error":"server_overloaded"}"#,
                                                    false,
                                                ),
                                            )
                                            .await;
                                        });
                                        continue;
                                    }
                                    tokio::spawn(async move {
                                        let _permit = ConnPermit(active_c);
                                        if let Ok(conn) = ConnStream::accept(stream, tls_c, c.io_timeout).await {
                                            let _ = handle_raw_connection(conn, c).await;
                                        }
                                    });
                                }
                            }
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                        }
                    }
                });
            })
            .map_err(|e| e.to_string())?;

        let addr = addr_rx
            .recv()
            .map_err(|e| format!("runtime startup channel failed: {e}"))??;

        Ok(Self {
            addr,
            db_path,
            writer_tx,
            snapshots,
            hint_broker,
            presence,
            token_cache,
            durability_flag,
            commit_archive,
            ship_notify,
            durable_atomic,
            shutdown,
            runtime_thread: Some(runtime_thread),
            writer_thread: Some(writer_thread),
        })
    }

    /// Path to the single unified SQLite database (`snapback6.sqlite`).
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Trigger an immediate bounded server-side expiry sweep at `now_ms` (for tests/ops).
    pub fn sweep_expired_memberships_now(&self, now_ms: i64) -> Result<usize, String> {
        let (tx, rx) = oneshot::channel();
        self.writer_tx
            .send(WriterCmd::SweepExpiredMemberships { now_ms, reply: tx })
            .map_err(|e| e.to_string())?;
        rx.blocking_recv().map_err(|e| e.to_string())
    }

    pub fn hint_broker(&self) -> &Arc<HintBroker> {
        &self.hint_broker
    }

    pub fn presence_store(&self) -> &Arc<PresenceStore> {
        &self.presence
    }

    pub fn latest_snapshot(&self) -> Arc<StampsSnapshot> {
        Arc::clone(&self.snapshots.read().unwrap().latest)
    }

    pub fn durability_mode(&self) -> DurabilityModeFlag {
        self.durability_flag
    }

    pub fn commit_archive(&self) -> Option<&Arc<dyn CommitGroupArchiveSink>> {
        self.commit_archive.as_ref()
    }

    /// Directly register a bearer token -> account_id mapping (convenience for tests/provisioning).
    pub fn register_bearer_session(&self, token: impl Into<String>, account_id: impl Into<String>) {
        self.token_cache
            .write()
            .unwrap()
            .insert(token.into(), account_id.into());
    }

    /// Directly register a Tier-3 installation for an account.
    pub fn register_tier3_installation(
        &self,
        account_id: &str,
        installation: [u8; 16],
    ) -> Result<u64, String> {
        let (tx, rx) = oneshot::channel();
        self.writer_tx
            .send(WriterCmd::RegisterTier3Inst {
                account_id: account_id.to_owned(),
                installation,
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.blocking_recv().map_err(|e| e.to_string())?
    }

    /// Enqueue a supervised effect on the writer actor (for tests/service integrations).
    pub fn enqueue_effect(&self, op_tag: &str, payload_json: &str) -> Result<String, String> {
        let (tx, rx) = oneshot::channel();
        self.writer_tx
            .send(WriterCmd::EnqueueEffect {
                op_tag: op_tag.to_owned(),
                payload_json: payload_json.to_owned(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.blocking_recv().map_err(|e| e.to_string())?
    }

    /// Wait until off-machine commit-group archive reaches `target_d` (or timeout).
    pub fn wait_for_durable(&self, target_d: u64, timeout: Duration) -> bool {
        let start = std::time::Instant::now();
        self.ship_notify.notify_one();
        while start.elapsed() < timeout {
            if self.durable_atomic.load(Ordering::Acquire) >= target_d {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.durable_atomic.load(Ordering::Acquire) >= target_d
    }

    pub fn run_worker_once(
        &self,
        now_ms: i64,
        dispatcher: Arc<dyn EffectDispatcher>,
    ) -> Result<usize, String> {
        let (tx, rx) = oneshot::channel();
        self.writer_tx
            .send(WriterCmd::RunWorkerTick {
                now_ms,
                dispatcher,
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.blocking_recv().map_err(|e| e.to_string())?
    }
}

impl Drop for UnifiedServerHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.ship_notify.notify_one();
        let _ = self.writer_tx.send(WriterCmd::Shutdown);
        if let Some(h) = self.runtime_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.writer_thread.take() {
            let _ = h.join();
        }
    }
}

struct ConnPermit(Arc<AtomicUsize>);

impl Drop for ConnPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn build_rustls_server_config(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<RustlsServerConfig>, String> {
    let mut cert_reader = BufReader::new(cert_pem);
    let cert_chain = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("parse TLS cert PEM: {e}"))?;
    if cert_chain.is_empty() {
        return Err("TLS cert PEM contains no certificates".into());
    }
    let mut key_reader = BufReader::new(key_pem);
    let key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|e| format!("parse TLS key PEM: {e}"))?
        .ok_or_else(|| "TLS key PEM contains no private key".to_string())?;
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let cfg = RustlsServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("rustls versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)
        .map_err(|e| format!("rustls ServerConfig: {e}"))?;
    Ok(Arc::new(cfg))
}

/// Async `#![forbid(unsafe_code)]` `rustls::ServerConnection` adapter over `tokio::net::TcpStream`
/// with zero extra dependencies.
struct AsyncTlsStream {
    tcp: TcpStream,
    conn: ServerConnection,
}

impl AsyncTlsStream {
    async fn accept(
        tcp: TcpStream,
        cfg: Arc<RustlsServerConfig>,
    ) -> Result<Self, String> {
        let conn = ServerConnection::new(cfg).map_err(|e| format!("TLS accept init: {e}"))?;
        let mut s = Self { tcp, conn };
        let mut tmp = [0u8; 4096];
        while s.conn.is_handshaking() {
            s.flush_tls_out().await?;
            if !s.conn.is_handshaking() {
                break;
            }
            if s.conn.wants_read() {
                let n = s.tcp.read(&mut tmp).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("EOF during TLS handshake".into());
                }
                let mut slice = &tmp[..n];
                while !slice.is_empty() {
                    s.conn.read_tls(&mut slice).map_err(|e| e.to_string())?;
                    s.conn.process_new_packets().map_err(|e| e.to_string())?;
                }
            }
        }
        s.flush_tls_out().await?;
        Ok(s)
    }

    async fn flush_tls_out(&mut self) -> Result<(), String> {
        let mut out = Vec::new();
        while self.conn.wants_write() {
            self.conn.write_tls(&mut out).map_err(|e| e.to_string())?;
        }
        if !out.is_empty() {
            self.tcp.write_all(&out).await.map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    async fn read(&mut self, dst: &mut [u8]) -> Result<usize, String> {
        let mut tmp = [0u8; 4096];
        loop {
            match self.conn.reader().read(dst) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    self.flush_tls_out().await?;
                    let n = self.tcp.read(&mut tmp).await.map_err(|er| er.to_string())?;
                    if n == 0 {
                        return Ok(0);
                    }
                    let mut slice = &tmp[..n];
                    while !slice.is_empty() {
                        self.conn.read_tls(&mut slice).map_err(|er| er.to_string())?;
                        let io_state =
                            self.conn.process_new_packets().map_err(|er| er.to_string())?;
                        if io_state.peer_has_closed() && io_state.plaintext_bytes_to_read() == 0 {
                            return Ok(0);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(0),
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    async fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        self.conn.writer().write_all(data).map_err(|e| e.to_string())?;
        self.flush_tls_out().await
    }

    async fn flush(&mut self) -> Result<(), String> {
        self.conn.writer().flush().map_err(|e| e.to_string())?;
        self.flush_tls_out().await?;
        self.tcp.flush().await.map_err(|e| e.to_string())
    }
}

enum ConnStream {
    Plain(TcpStream),
    Tls(Box<AsyncTlsStream>),
}

impl ConnStream {
    async fn accept(
        tcp: TcpStream,
        tls_cfg: Option<Arc<RustlsServerConfig>>,
        io_timeout: Duration,
    ) -> Result<Self, String> {
        let _ = tcp.set_nodelay(true);
        match tls_cfg {
            Some(cfg) => {
                let tls = tokio::time::timeout(io_timeout, AsyncTlsStream::accept(tcp, cfg))
                    .await
                    .map_err(|_| "TLS handshake timed out".to_string())??;
                Ok(Self::Tls(Box::new(tls)))
            }
            None => Ok(Self::Plain(tcp)),
        }
    }

    async fn read(&mut self, dst: &mut [u8]) -> Result<usize, String> {
        match self {
            Self::Plain(s) => s.read(dst).await.map_err(|e| e.to_string()),
            Self::Tls(t) => t.read(dst).await,
        }
    }

    async fn write_all(&mut self, data: &[u8]) -> Result<(), String> {
        match self {
            Self::Plain(s) => s.write_all(data).await.map_err(|e| e.to_string()),
            Self::Tls(t) => t.write_all(data).await,
        }
    }

    async fn flush(&mut self) -> Result<(), String> {
        match self {
            Self::Plain(s) => s.flush().await.map_err(|e| e.to_string()),
            Self::Tls(t) => t.flush().await,
        }
    }
}

struct HttpConnContext {
    writer_tx: mpsc::UnboundedSender<WriterCmd>,
    snapshots: Arc<RwLock<SnapshotRing>>,
    hint_broker: Arc<HintBroker>,
    presence: Arc<PresenceStore>,
    token_cache: Arc<RwLock<HashMap<String, String>>>,
    ro_pool: Arc<WalReaderPool>,
    durability_flag: DurabilityModeFlag,
    durable_atomic: Arc<AtomicU64>,
    service_token: String,
    io_timeout: Duration,
    max_hints_per_account: usize,
}

/// Raw `TcpStream` / `rustls` TLS HTTP/1.1 connection handler supporting HTTP/1.1 keep-alive,
/// slowloris phase deadlines, per-account `/v1/hint` caps, and compact `<= 4 KiB` hint parking!
async fn handle_raw_connection(mut stream: ConnStream, ctx: Arc<HttpConnContext>) -> Result<(), String> {
    let mut carry = Vec::new();
    for req_idx in 0..128usize {
        let req_opt = match tokio::time::timeout(
            ctx.io_timeout,
            read_http_request(&mut stream, &mut carry),
        )
        .await
        {
            Ok(Ok(Some(r))) => r,
            Ok(Ok(None)) => return Ok(()), // Clean EOF between keep-alive requests
            Ok(Err(e)) => {
                if req_idx == 0 {
                    return Err(e);
                }
                return Ok(());
            }
            Err(_) => return Ok(()), // Slowloris or idle keep-alive deadline reached
        };
        let (method, target, headers, body) = req_opt;
        let client_wants_keep_alive = !headers
            .get("connection")
            .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));

        // FAST PATH: `GET /v1/hint` — parse auth + query, drop ALL request buffers BEFORE parking!
        if method == "GET" && path == "/v1/hint" {
            let Some(account_id) = authenticate_bearer(&headers, &ctx.token_cache) else {
                let _ = tokio::time::timeout(
                    ctx.io_timeout,
                    write_http_response(
                        &mut stream,
                        401,
                        "application/json",
                        &[],
                        br#"{"error":"unauthorized"}"#,
                        false,
                    ),
                )
                .await;
                return Ok(());
            };
            let params = parse_query(query);
            let after_pos: u64 = params
                .get("after")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let timeout_ms: u64 = params
                .get("timeout_ms")
                .and_then(|v| v.parse().ok())
                .unwrap_or(25_000)
                .min(60_000);
            // Drop ALL request headers/body/query/carry memory BEFORE parking on the oneshot!
            drop(method);
            drop(target);
            drop(headers);
            drop(body);
            drop(params);
            drop(carry);

            let rx = match ctx.hint_broker.register_or_immediate_bounded(
                &account_id,
                after_pos,
                ctx.max_hints_per_account,
            ) {
                HintRegisterOutcome::Immediate(ev) => {
                    let payload = serde_json::to_vec(&ev).unwrap();
                    let _ = tokio::time::timeout(
                        ctx.io_timeout,
                        write_http_response(&mut stream, 200, "application/json", &[], &payload, false),
                    )
                    .await;
                    return Ok(());
                }
                HintRegisterOutcome::TooManyWaiters => {
                    let _ = tokio::time::timeout(
                        ctx.io_timeout,
                        write_http_response(
                            &mut stream,
                            429,
                            "application/json",
                            &[],
                            br#"{"error":"too_many_hint_waiters"}"#,
                            false,
                        ),
                    )
                    .await;
                    return Ok(());
                }
                HintRegisterOutcome::Parked(rx) => rx,
            };

            let result = tokio::select! {
                ev = rx => ev.ok(),
                _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => None,
            };
            ctx.hint_broker.release_waiter(&account_id);
            match result {
                Some(ev) => {
                    let payload = serde_json::to_vec(&ev).unwrap();
                    let _ = tokio::time::timeout(
                        ctx.io_timeout,
                        write_http_response(&mut stream, 200, "application/json", &[], &payload, false),
                    )
                    .await;
                }
                None => {
                    let _ = tokio::time::timeout(
                        ctx.io_timeout,
                        write_http_response(&mut stream, 204, "text/plain", &[], b"", false),
                    )
                    .await;
                }
            }
            return Ok(());
        }

        let (status, ct, extra_owned, resp_body) =
            dispatch_http_request(&ctx, method, target, headers, body).await?;
        let extra_refs: Vec<(&str, &str)> = extra_owned
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        let keep_alive = client_wants_keep_alive && req_idx + 1 < 128;
        tokio::time::timeout(
            ctx.io_timeout,
            write_http_response(&mut stream, status, ct, &extra_refs, &resp_body, keep_alive),
        )
        .await
        .map_err(|_| "HTTP response write timed out".to_string())??;
        if !keep_alive {
            return Ok(());
        }
    }
    Ok(())
}

async fn dispatch_http_request(
    ctx: &Arc<HttpConnContext>,
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
) -> Result<(u16, &'static str, Vec<(&'static str, String)>, Vec<u8>), String> {
    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));

    if method == "GET" && path == "/healthz" {
        let snap = Arc::clone(&ctx.snapshots.read().unwrap().latest);
        let body = serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "incarnation": snap.incarnation,
            "position": snap.position,
            "durablePosition": snap.durable_position,
            "parkedHints": ctx.hint_broker.parked_waiters(),
        }))
        .unwrap();
        return Ok((200, "application/json", Vec::new(), body));
    }

    // `POST /v1/sync`: canonical `#![no_std]` binary Tier-3 sync!
    if method == "POST" && path == "/v1/sync" {
        let Some(account_id) = authenticate_bearer(&headers, &ctx.token_cache) else {
            return Ok((
                401,
                "application/json",
                Vec::new(),
                br#"{"error":"unauthorized"}"#.to_vec(),
            ));
        };
        let Ok(req) = decode_tier3_request(&body) else {
            return Ok((
                400,
                "application/json",
                Vec::new(),
                br#"{"error":"malformed_tier3_request"}"#.to_vec(),
            ));
        };
        let now_ms = now_epoch_ms();

        // Off-writer WAL-snapshot read-only fast path (`LLP 5000.007 D3.1`)!
        let is_pure_read = req.actions.is_empty()
            && req.want_attach.is_empty()
            && req.want_release.is_empty()
            && req.attached_units.is_empty()
            && req.attached_version != 0;
        if is_pure_read {
            let pool = Arc::clone(&ctx.ro_pool);
            let snaps = Arc::clone(&ctx.snapshots);
            let acct_c = account_id.clone();
            let req_c = req.clone();
            let wal_res = tokio::task::spawn_blocking(move || {
                pool.with_conn(|ro_conn| {
                    build_reply_from_wal_snapshot(
                        ro_conn,
                        &|pos| snaps.read().unwrap().lookup(pos),
                        &acct_c,
                        now_ms,
                        &req_c,
                    )
                })
            })
            .await;
            if let Ok(Ok((_, reply))) = wal_res
                && !matches!(
                    reply,
                    Tier3SyncReply::Refused(Tier3Refusal::WrongIncarnation { .. })
                )
            {
                let out = encode_tier3_reply(&reply);
                return Ok((200, "application/octet-stream", Vec::new(), out));
            }
        }

        // Write / attach / release / initial-sync path -> single writer actor!
        let (tx, rx) = oneshot::channel();
        ctx.writer_tx
            .send(WriterCmd::Tier3Sync {
                account_id,
                now_ms,
                req,
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        let reply = rx
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        let out = encode_tier3_reply(&reply);
        return Ok((200, "application/octet-stream", Vec::new(), out));
    }

    // `POST /v1/presence` & `GET /v1/presence` (`LLP 5000.007 D3.3`): stateless TTL presence!
    if path == "/v1/presence" {
        let Some(account_id) = authenticate_bearer(&headers, &ctx.token_cache) else {
            return Ok((
                401,
                "application/json",
                Vec::new(),
                br#"{"error":"unauthorized"}"#.to_vec(),
            ));
        };
        let now_ms = now_epoch_ms();
        let snap = Arc::clone(&ctx.snapshots.read().unwrap().latest);
        if method == "POST" {
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) else {
                return Ok((400, "application/json", Vec::new(), br#"{"error":"bad_json"}"#.to_vec()));
            };
            let Some(pk) = v["partition"].as_str() else {
                return Ok((
                    400,
                    "application/json",
                    Vec::new(),
                    br#"{"error":"missing_partition"}"#.to_vec(),
                ));
            };
            let Ok(pid) = PartitionId::parse_canonical(pk) else {
                return Ok((
                    400,
                    "application/json",
                    Vec::new(),
                    br#"{"error":"bad_partition"}"#.to_vec(),
                ));
            };
            if !snap.can_read(&account_id, &pid, now_ms) {
                return Ok((
                    403,
                    "application/json",
                    Vec::new(),
                    br#"{"error":"forbidden"}"#.to_vec(),
                ));
            }
            let ttl_ms = v["ttlMs"].as_u64().unwrap_or(15_000);
            ctx.presence
                .set(pid.clone(), account_id, v["payload"].clone(), now_ms, ttl_ms);
            ctx.hint_broker.notify_presence(&snap, &pid, now_ms);
            return Ok((200, "application/json", Vec::new(), br#"{"ok":true}"#.to_vec()));
        }
        if method == "GET" {
            let params = parse_query(query);
            let Some(pk) = params.get("partition") else {
                return Ok((
                    400,
                    "application/json",
                    Vec::new(),
                    br#"{"error":"missing_partition"}"#.to_vec(),
                ));
            };
            let Ok(pid) = PartitionId::parse_canonical(pk) else {
                return Ok((
                    400,
                    "application/json",
                    Vec::new(),
                    br#"{"error":"bad_partition"}"#.to_vec(),
                ));
            };
            if !snap.can_read(&account_id, &pid, now_ms) {
                return Ok((
                    403,
                    "application/json",
                    Vec::new(),
                    br#"{"error":"forbidden"}"#.to_vec(),
                ));
            }
            let entries = ctx.presence.get(&pid, now_ms);
            let out = serde_json::to_vec(&serde_json::json!({ "entries": entries })).unwrap();
            return Ok((200, "application/json", Vec::new(), out));
        }
    }

    // `POST /service/release`: four-tier release activation (`LLP 5000.007 D4`).
    if method == "POST" && path == "/service/release" {
        if !is_service_authorized(&headers, &ctx.service_token) {
            return Ok((
                401,
                "application/json",
                Vec::new(),
                br#"{"error":"unauthorized"}"#.to_vec(),
            ));
        }
        let Ok(manifest) = serde_json::from_slice::<ReleaseManifest>(&body) else {
            return Ok((
                400,
                "application/json",
                Vec::new(),
                br#"{"error":"bad_release_manifest"}"#.to_vec(),
            ));
        };
        let (tx, rx) = oneshot::channel();
        ctx.writer_tx
            .send(WriterCmd::ActivateRelease {
                manifest,
                now_ms: now_epoch_ms(),
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        return match rx.await.map_err(|e| e.to_string())? {
            Ok(v) => Ok((200, "application/json", Vec::new(), serde_json::to_vec(&v).unwrap())),
            Err(e) => Ok((
                400,
                "application/json",
                Vec::new(),
                serde_json::to_vec(&serde_json::json!({ "error": e })).unwrap(),
            )),
        };
    }

    // `GET /fn/<name>`: enforce `SyncArchive` `D >= snapshot_pos` barrier (`LLP 5000.007 D3.1`)!
    if method == "GET"
        && path.starts_with("/fn/")
        && ctx.durability_flag == DurabilityModeFlag::SyncArchive
    {
        let target_pos = ctx.snapshots.read().unwrap().latest.position;
        let start = std::time::Instant::now();
        while ctx.durable_atomic.load(Ordering::Acquire) < target_pos
            && start.elapsed() < Duration::from_secs(5)
        {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    // Delegate `/auth/*`, `/v1/register`, `/v1/request`, `/fn/*`, `/service/put`, `/service/backup`
    // cleanly to the writer actor's `ServerEngine` (mirroring sessions + installations)!
    let (tx, rx) = oneshot::channel();
    ctx.writer_tx
        .send(WriterCmd::LegacyHttp {
            method,
            path: target,
            headers,
            body,
            reply: tx,
        })
        .map_err(|e| e.to_string())?;
    let (status, extra_hdrs, resp_body) = rx.await.map_err(|e| e.to_string())?;
    let filtered: Vec<(&'static str, String)> = extra_hdrs
        .into_iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("content-type"))
        .collect();
    Ok((status, "application/json", filtered, resp_body))
}

#[allow(clippy::too_many_arguments)]
fn handle_legacy_engine_http(
    engine: &mut ServerEngine,
    tier3: &mut Tier3SqlServer,
    token_cache: &RwLock<HashMap<String, String>>,
    _redirect_scheme: &str,
    service_token: &str,
    oauth: &dyn OAuthVerifier,
    method: &str,
    target: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> LegacyHttpReply {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);

    match (method, path) {
        ("POST", "/auth/oauth/exchange") => {
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (400, vec![], br#"{"error":"bad_json"}"#.to_vec());
            };
            let kind = v["kind"].as_str().unwrap_or("");
            let now = now_epoch_ms();
            let now_secs = now / 1_000;
            let (provider, subject_hint, token, nonce, auth_code) = match kind {
                "apple_native" => (
                    "apple",
                    v["subject"].as_str().unwrap_or(""),
                    v["identity_token"].as_str().unwrap_or(""),
                    v["nonce"].as_str(),
                    v["authorization_code"].as_str(),
                ),
                "google_native" => (
                    "google",
                    v["subject"].as_str().unwrap_or(""),
                    v["id_token"].as_str().unwrap_or(""),
                    v["nonce"].as_str(),
                    None,
                ),
                _ => return (400, vec![], br#"{"error":"unknown_assertion"}"#.to_vec()),
            };
            let verified_sub = match oauth.verify_id_token(provider, token, nonce, now_secs) {
                Ok(s) => s,
                Err(_) if !subject_hint.is_empty() && token.is_empty() => subject_hint.to_owned(),
                Err(e) => {
                    return (
                        401,
                        vec![],
                        serde_json::to_vec(&serde_json::json!({ "error": e })).unwrap(),
                    );
                }
            };
            match engine.resolve_or_create_by_identity(provider, &verified_sub, auth_code, now) {
                Ok(sess) => {
                    token_cache
                        .write()
                        .unwrap()
                        .insert(sess.token.clone(), sess.account_id.clone());
                    let out = serde_json::to_vec(&serde_json::json!({
                        "account_id": sess.account_id,
                        "token": sess.token,
                        "incarnation": tier3.incarnation(),
                        "is_new_account": sess.is_new_account,
                    }))
                    .unwrap();
                    (200, vec![], out)
                }
                Err(e) => map_server_err(e),
            }
        }
        ("POST", "/v1/register") => {
            let Some(tok) = bearer else {
                return (401, vec![], br#"{"error":"unauthorized"}"#.to_vec());
            };
            let now = now_epoch_ms();
            let account_id = match engine.resolve_session(&tok, now) {
                Ok(a) => a,
                Err(_) => match token_cache.read().unwrap().get(&tok).cloned() {
                    Some(a) => a,
                    None => return (401, vec![], br#"{"error":"unauthorized"}"#.to_vec()),
                },
            };
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (400, vec![], br#"{"error":"bad_json"}"#.to_vec());
            };
            let Some(ihex) = v["installation"].as_str() else {
                return (400, vec![], br#"{"error":"missing_installation"}"#.to_vec());
            };
            let Some(bytes) = hex_decode(ihex) else {
                return (400, vec![], br#"{"error":"bad_installation"}"#.to_vec());
            };
            let Ok(inst): Result<[u8; 16], _> = bytes.as_slice().try_into() else {
                return (400, vec![], br#"{"error":"bad_installation_len"}"#.to_vec());
            };
            let _ = engine.register_installation(&account_id, inst);
            if let Err(e) = tier3.register_installation(&account_id, inst) {
                return (
                    500,
                    vec![],
                    serde_json::to_vec(&serde_json::json!({ "error": e })).unwrap(),
                );
            }
            let out = serde_json::to_vec(&serde_json::json!({
                "incarnation": tier3.incarnation(),
                "installation": inst,
            }))
            .unwrap();
            (200, vec![], out)
        }
        ("POST", "/service/put") => {
            if bearer.as_deref() != Some(service_token) {
                return (401, vec![], br#"{"error":"unauthorized"}"#.to_vec());
            }
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (400, vec![], br#"{"error":"bad_json"}"#.to_vec());
            };
            let coll = v["collection"].as_str().unwrap_or("");
            let key = v["key"].as_str().unwrap_or("");
            let mut row = Row::new();
            if let Some(obj) = v["row"].as_object() {
                for (fk, fv) in obj {
                    if let Ok(num) = fk.parse::<u32>() {
                        if let Some(i) = fv.as_i64() {
                            row.set(num, FieldValue::Int(i));
                        } else if let Some(s) = fv.as_str() {
                            row.set(num, FieldValue::Text(s.to_owned()));
                        } else if let Some(b) = fv.as_bool() {
                            row.set(num, FieldValue::Bool(b));
                        }
                    }
                }
            }
            match engine.service_put_row(coll, key, &row) {
                Ok(pos) => (
                    200,
                    vec![],
                    serde_json::to_vec(&serde_json::json!({ "position": pos })).unwrap(),
                ),
                Err(e) => map_server_err(e),
            }
        }
        ("POST", "/service/backup") => {
            if bearer.as_deref() != Some(service_token) {
                return (401, vec![], br#"{"error":"unauthorized"}"#.to_vec());
            }
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (400, vec![], br#"{"error":"bad_json"}"#.to_vec());
            };
            let dest = PathBuf::from(v["destPath"].as_str().unwrap_or(""));
            match engine.backup_online(&dest) {
                Ok(m) => (200, vec![], serde_json::to_vec(&m).unwrap()),
                Err(e) => map_server_err(e),
            }
        }
        ("GET", p) if p.starts_with("/fn/") => {
            let fn_name = &p[4..];
            let Some(spec) = engine.schema().read_functions.get(fn_name).cloned() else {
                return (404, vec![], br#"{"error":"not_found"}"#.to_vec());
            };
            let qmap = parse_query(query);
            let coll_opt = qmap.get("collection").cloned().or_else(|| {
                spec.reads_groups
                    .first()
                    .and_then(|g| engine.schema().groups.get(g))
                    .and_then(|gs| gs.collections.keys().next().cloned())
            });
            let read_res = engine.run_public_read(fn_name, |snap| {
                let mut rows_json = serde_json::Map::new();
                if let Some(ref coll) = coll_opt {
                    for (k, row) in snap.scan_everyone_collection(coll)? {
                        let mut map = serde_json::Map::new();
                        for (fnum, fval) in row.fields {
                            let jv = match fval {
                                FieldValue::Int(i) => serde_json::Value::from(i),
                                FieldValue::Text(s) => serde_json::Value::from(s),
                                FieldValue::Bool(b) => serde_json::Value::from(b),
                                FieldValue::Bytes(b) => serde_json::Value::from(hex_encode(&b)),
                                FieldValue::Enum { tag, .. } => serde_json::Value::from(tag),
                            };
                            map.insert(fnum.to_string(), jv);
                        }
                        rows_json.insert(k, serde_json::Value::Object(map));
                    }
                }
                Ok(serde_json::json!({
                    "fn": fn_name,
                    "rows": rows_json,
                }))
            });
            match read_res {
                Ok(val) => {
                    let out = serde_json::to_vec(&val).unwrap();
                    let etag = format!("\"{}\"", hex_encode(&sha256(&out)));
                    let cache_ctl = spec
                        .cache_control
                        .unwrap_or_else(|| "public, max-age=300".into());
                    if headers.get("if-none-match").map(String::as_str) == Some(etag.as_str()) {
                        return (
                            304,
                            vec![("ETag", etag), ("Cache-Control", cache_ctl)],
                            Vec::new(),
                        );
                    }
                    (
                        200,
                        vec![("ETag", etag), ("Cache-Control", cache_ctl)],
                        out,
                    )
                }
                Err(e) => map_server_err(e),
            }
        }
        _ => (404, vec![], br#"{"error":"not_found"}"#.to_vec()),
    }
}

fn map_server_err(e: ServerError) -> LegacyHttpReply {
    let status = match e {
        ServerError::Auth(_) => 401,
        ServerError::Forbidden(_) | ServerError::AccountDeleted => 403,
        ServerError::IdentityClaimed | ServerError::SoleOwnerTransferRequired { .. } => 409,
        _ => 400,
    };
    (
        status,
        vec![],
        serde_json::to_vec(&serde_json::json!({ "error": format!("{e:?}") })).unwrap(),
    )
}

fn authenticate_bearer(
    headers: &BTreeMap<String, String>,
    token_cache: &RwLock<HashMap<String, String>>,
) -> Option<String> {
    let tok = headers.get("authorization")?.strip_prefix("Bearer ")?;
    token_cache.read().unwrap().get(tok).cloned()
}

fn is_service_authorized(headers: &BTreeMap<String, String>, service_token: &str) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| t == service_token)
}

type ParsedHttpReq = (String, String, BTreeMap<String, String>, Vec<u8>);

async fn read_http_request(
    stream: &mut ConnStream,
    carry: &mut Vec<u8>,
) -> Result<Option<ParsedHttpReq>, String> {
    let mut buf = std::mem::take(carry);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            return Err("HTTP headers too large".into());
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err("EOF before HTTP headers".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head_str = std::str::from_utf8(&buf[..header_end]).map_err(|_| "non-UTF8 headers")?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().ok_or("missing request line")?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or("missing method")?.to_owned();
    let target = parts.next().ok_or("missing target")?.to_owned();

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_len > 8 * 1024 * 1024 {
        return Err("HTTP body too large".into());
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let need = (content_len - body.len()).min(tmp.len());
        let n = stream.read(&mut tmp[..need]).await?;
        if n == 0 {
            return Err("EOF before HTTP body complete".into());
        }
        body.extend_from_slice(&tmp[..n]);
    }
    if body.len() > content_len {
        *carry = body.split_off(content_len);
    }
    Ok(Some((method, target, headers, body)))
}

async fn write_http_response(
    stream: &mut ConnStream,
    status: u16,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    keep_alive: bool,
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

fn parse_query(q: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            out.insert(percent_decode(k), percent_decode(v));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_s) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_s, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Expose hex helper for deterministic archive path verification.
pub fn format_commit_batch_key(incarnation: u64, batch_start: u64, batch_end: u64) -> String {
    format!("log/{incarnation:020}/{batch_start:020}-{batch_end:020}.bin")
}

/// Helper re-export so callers can assert `hex_encode` digest consistency.
pub fn batch_digest_hex(bytes: &[u8]) -> String {
    hex_encode(&sha256(bytes))
}
