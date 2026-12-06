//! Transactional SQLite server core: schema-checked data plane, logical archive
//! hooks, identity doors, two-phase `deleting` -> `deleted` co-owner-safe account
//! deletion, and scoped read-only snapshots for §3.7 functions.

// @ref LLP 5000.003#d2-transactional-identity-doors-in-the-server--first-party-oauth-front-door-module — deterministic identity doors with zero outbound HTTP
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use p256::ecdsa::SigningKey;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use snapback6_schema::{Audience, FunctionAudience, Schema};
use snapback6_wire::row::{Operation, Row};
use snapback6_wire::{
    ActionOutcome, ClientVersion, Installation, Limits, ResponseKind, RowImage, SyncReply,
    SyncRequest, SyncResponse, UpdateRequiredInfo, Verdict, WireRefusal, genesis_chain, hex_encode,
    next_chain, sha256,
};

use crate::archive::{
    ArchiveSink, BackupManifest, DirectoryArchive, DurabilityMode, LogicalChange, LogicalLogRecord,
    backup_online,
};
use crate::auth_crypto::{AppleP8Signer, load_or_create_key, seal_aead, unseal_aead};

#[derive(Clone, Debug)]
pub struct CompatibilityPolicy {
    pub min_protocol_version: u16,
    pub min_schema_family: u32,
    pub min_schema_revision: u32,
    pub min_app_build: u32,
    pub update_url: String,
    pub message: String,
}

impl Default for CompatibilityPolicy {
    fn default() -> Self {
        Self {
            min_protocol_version: snapback6_wire::PROTOCOL_VERSION,
            min_schema_family: 1,
            min_schema_revision: 1,
            min_app_build: 1,
            update_url: String::new(),
            message: "Please update to the latest version".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerError {
    Auth(String),
    AccountDeleted,
    IdentityClaimed,
    SoleOwnerTransferRequired { blocking_partitions: Vec<String> },
    UpdateRequired(UpdateRequiredInfo),
    Forbidden(String),
    InvalidInput(String),
    Internal(String),
}

#[derive(Clone, Debug)]
pub struct SessionIssued {
    pub account_id: String,
    pub token: String,
    pub incarnation: u64,
    pub is_new_account: bool,
}

#[derive(Clone, Debug)]
pub struct RevocationEffect {
    pub effect_id: String,
    pub account_id: String,
    pub provider: String,
    pub refresh_token: String,
    pub apple_client_secret_jwt: Option<String>,
}

/// Server-scoped read-only snapshot handle passed to §3.7 read functions
/// (enforcing `reads_groups` at runtime so `public` functions can read ONLY
/// `everyone` groups — LLP 5000.004 D2).
// @ref LLP 5000.004#d2-hard-fenced-public-get-read-functions-amending-llp-5000-37 — runtime-enforced scoped read-only snapshot handle
pub struct ScopedReadSnapshot<'a> {
    conn: &'a Connection,
    schema: &'a Schema,
    allowed_groups: Vec<String>,
}

impl<'a> ScopedReadSnapshot<'a> {
    pub fn scan_everyone_collection(
        &self,
        collection: &str,
    ) -> Result<BTreeMap<String, Row>, ServerError> {
        let Some((gname, group, _)) = self.schema.find_collection(collection) else {
            return Err(ServerError::InvalidInput(format!(
                "unknown collection `{collection}`"
            )));
        };
        if !self.allowed_groups.iter().any(|g| g == gname) {
            return Err(ServerError::Forbidden(format!(
                "read function not authorized to read group `{gname}`"
            )));
        }
        if group.audience != Audience::Everyone {
            return Err(ServerError::Forbidden(format!(
                "public snapshot handle may read Everyone groups only; `{gname}` is {:?}",
                group.audience
            )));
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT row_key, value FROM sb6_rows
                 WHERE partition_key = 'everyone' AND collection = ?1
                 ORDER BY row_key",
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let mut rows = stmt
            .query(params![collection])
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let mut out = BTreeMap::new();
        while let Some(r) = rows.next().map_err(|e| ServerError::Internal(e.to_string()))? {
            let key: String = r.get(0).map_err(|e| ServerError::Internal(e.to_string()))?;
            let bytes: Vec<u8> = r.get(1).map_err(|e| ServerError::Internal(e.to_string()))?;
            let row = Row::decode(&bytes)
                .map_err(|_| ServerError::Internal("corrupt row bytes".into()))?;
            out.insert(key, row);
        }
        Ok(out)
    }
}

pub struct ServerEngine {
    conn: Connection,
    schema: Schema,
    limits: Limits,
    durability: DurabilityMode,
    archive: Option<Box<dyn ArchiveSink>>,
    /// Unflushed logical records awaiting off-machine archive acknowledgement (for `AsyncArchive`).
    pending_archive: VecDeque<LogicalLogRecord>,
    compat: CompatibilityPolicy,
    service_token_digest: String,
    sealing_key: [u8; 32],
    tombstone_pepper: [u8; 32],
    apple_signer: AppleP8Signer,
}

impl ServerEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        sqlite_path: &Path,
        schema: Schema,
        limits: Limits,
        incarnation: u64,
        durability: DurabilityMode,
        archive: Option<DirectoryArchive>,
        service_token: &str,
    ) -> Result<Self, String> {
        let sink: Option<Box<dyn ArchiveSink>> = archive.map(|a| Box::new(a) as Box<dyn ArchiveSink>);
        Self::open_with_sink(
            sqlite_path,
            schema,
            limits,
            incarnation,
            durability,
            sink,
            service_token,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_with_sink(
        sqlite_path: &Path,
        schema: Schema,
        limits: Limits,
        incarnation: u64,
        durability: DurabilityMode,
        archive: Option<Box<dyn ArchiveSink>>,
        service_token: &str,
    ) -> Result<Self, String> {
        snapback6_schema::validate(&schema).map_err(|e| format!("invalid schema: {e}"))?;
        if let Some(parent) = sqlite_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let conn = Connection::open(sqlite_path).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS sb6_meta (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 incarnation INTEGER NOT NULL,
                 position INTEGER NOT NULL,
                 durable_position INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sb6_rows (
                 partition_key TEXT NOT NULL,
                 collection TEXT NOT NULL,
                 row_key TEXT NOT NULL,
                 value BLOB NOT NULL,
                 updated_pos INTEGER NOT NULL,
                 PRIMARY KEY (partition_key, collection, row_key)
             );
             CREATE TABLE IF NOT EXISTS sb6_gone (
                 partition_key TEXT NOT NULL,
                 collection TEXT NOT NULL,
                 row_key TEXT NOT NULL,
                 gone_pos INTEGER NOT NULL,
                 PRIMARY KEY (partition_key, collection, row_key)
             );
             CREATE TABLE IF NOT EXISTS sb6_accounts (
                 account_id TEXT PRIMARY KEY,
                 kind TEXT NOT NULL,
                 status TEXT NOT NULL,
                 auth_epoch INTEGER NOT NULL,
                 deleted_at INTEGER
             );
             CREATE TABLE IF NOT EXISTS sb6_identities (
                 provider TEXT NOT NULL,
                 subject TEXT NOT NULL,
                 account_id TEXT NOT NULL,
                 PRIMARY KEY (provider, subject)
             );
             CREATE TABLE IF NOT EXISTS sb6_sessions (
                 token_digest TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 auth_epoch INTEGER NOT NULL,
                 expires_at INTEGER NOT NULL,
                 revoked INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS sb6_installations (
                 installation_hex TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 frontier INTEGER NOT NULL,
                 acknowledged INTEGER NOT NULL,
                 chain BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sb6_verdicts (
                 installation_hex TEXT NOT NULL,
                 action_number INTEGER NOT NULL,
                 accepted INTEGER NOT NULL,
                 reason INTEGER NOT NULL,
                 decision_pos INTEGER NOT NULL,
                 chain BLOB NOT NULL,
                 PRIMARY KEY (installation_hex, action_number)
             );
             CREATE TABLE IF NOT EXISTS sb6_shared_memberships (
                 partition_id TEXT NOT NULL,
                 account_id TEXT NOT NULL,
                 role TEXT NOT NULL,
                 PRIMARY KEY (partition_id, account_id)
             );
             CREATE TABLE IF NOT EXISTS sb6_revocation_tokens (
                 account_id TEXT NOT NULL,
                 provider TEXT NOT NULL,
                 sealed_token TEXT NOT NULL,
                 PRIMARY KEY (account_id, provider)
             );
             CREATE TABLE IF NOT EXISTS sb6_revocation_effects (
                 effect_id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 provider TEXT NOT NULL,
                 sealed_token TEXT NOT NULL,
                 delivered INTEGER NOT NULL DEFAULT 0,
                 decision_pos INTEGER NOT NULL DEFAULT 0,
                 lease_until INTEGER NOT NULL DEFAULT 0,
                 attempts INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS sb6_deletion_tombstones (
                 installation_digest TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 deleted_at INTEGER NOT NULL
             );",
        )
        .map_err(|e| e.to_string())?;

        let has_meta: Option<i64> = conn
            .query_row("SELECT incarnation FROM sb6_meta WHERE id = 1", [], |r| r.get(0))
            .optional()
            .map_err(|e| e.to_string())?;
        if has_meta.is_none() {
            conn.execute(
                "INSERT INTO sb6_meta (id, incarnation, position, durable_position) VALUES (1, ?1, 0, 0)",
                params![incarnation as i64],
            )
            .map_err(|e| e.to_string())?;
        }

        let service_token_digest = hex_encode(&sha256(service_token.as_bytes()));
        let key_dir = sqlite_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(".keys");
        let sealing_key = load_or_create_key(&key_dir.join("sealing.key"))?;
        let tombstone_pepper = load_or_create_key(&key_dir.join("tombstone.key"))?;
        let dev_apple_sk_bytes = load_or_create_key(&key_dir.join("apple-dev-p256.key"))?;
        let dev_apple_sk = SigningKey::from_bytes((&dev_apple_sk_bytes).into())
            .map_err(|e| format!("init dev P-256 key: {e}"))?;
        let apple_signer = AppleP8Signer::from_signing_key(
            "APPLE_KEY_V1",
            "TEAM_DEV",
            "com.snapback6.app",
            dev_apple_sk,
        );
        Ok(Self {
            conn,
            schema,
            limits,
            durability,
            archive,
            pending_archive: VecDeque::new(),
            compat: CompatibilityPolicy::default(),
            service_token_digest,
            sealing_key,
            tombstone_pepper,
            apple_signer,
        })
    }

    pub fn set_sealing_key(&mut self, key: [u8; 32]) {
        self.sealing_key = key;
    }

    pub fn set_tombstone_pepper(&mut self, pepper: [u8; 32]) {
        self.tombstone_pepper = pepper;
    }

    pub fn set_apple_signer(&mut self, signer: AppleP8Signer) {
        self.apple_signer = signer;
    }

    pub fn apple_signer(&self) -> &AppleP8Signer {
        &self.apple_signer
    }

    pub fn set_compat_policy(&mut self, policy: CompatibilityPolicy) {
        self.compat = policy;
    }

    pub fn incarnation(&self) -> u64 {
        self.conn
            .query_row("SELECT incarnation FROM sb6_meta WHERE id = 1", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0) as u64
    }

    pub fn position(&self) -> u64 {
        self.conn
            .query_row("SELECT position FROM sb6_meta WHERE id = 1", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0) as u64
    }

    pub fn durable_position(&self) -> u64 {
        self.conn
            .query_row("SELECT durable_position FROM sb6_meta WHERE id = 1", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0) as u64
    }

    pub fn account_count(&self) -> u64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM sb6_accounts", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as u64
    }

    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    pub fn verify_service_token(&self, token: &str) -> bool {
        hex_encode(&sha256(token.as_bytes())) == self.service_token_digest
    }

    /// Check client compatibility for sync & authenticated doors (NEVER called for public GETs!).
    pub fn check_client_version(&self, v: &ClientVersion) -> Result<(), UpdateRequiredInfo> {
        if v.protocol_version < self.compat.min_protocol_version
            || v.schema_family < self.compat.min_schema_family
            || (v.schema_family == self.compat.min_schema_family
                && v.schema_revision < self.compat.min_schema_revision)
            || v.app_build < self.compat.min_app_build
        {
            return Err(UpdateRequiredInfo {
                min_protocol_version: self.compat.min_protocol_version,
                min_schema_family: self.compat.min_schema_family,
                min_schema_revision: self.compat.min_schema_revision,
                min_app_build: self.compat.min_app_build,
                update_url: self.compat.update_url.clone(),
                message: self.compat.message.clone(),
            });
        }
        Ok(())
    }

    pub fn effective_gate_pos(&self) -> u64 {
        match self.durability {
            DurabilityMode::Ephemeral => self.position(),
            DurabilityMode::AsyncArchive | DurabilityMode::SyncArchive => self.durable_position(),
        }
    }

    pub fn durability_mode(&self) -> DurabilityMode {
        self.durability
    }

    /// Flush every pending logical write-set record contiguously to the off-machine
    /// archive and advance `durable_position` (`D`) strictly to the acknowledged prefix.
    // @ref LLP 5000.005#d1-unified-off-machine-archive--live-snapshots-compliance-barriers-and-p9p11-amendments-amending-llp-5000-102--llp-5000000 — contiguous off-machine prefix advancement
    pub fn flush_archive_prefix(&mut self) -> Result<u64, ServerError> {
        let Some(ref mut archive) = self.archive else {
            return Ok(self.durable_position());
        };
        let mut acked = archive.contiguous_acked();
        while let Some(rec) = self.pending_archive.pop_front() {
            acked = archive
                .append_contiguous(&rec)
                .map_err(ServerError::Internal)?;
        }
        self.conn
            .execute(
                "UPDATE sb6_meta SET durable_position = ?1 WHERE id = 1",
                params![acked as i64],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        Ok(acked)
    }

    fn record_logical(&mut self, record: LogicalLogRecord, require_barrier: bool) -> Result<(), ServerError> {
        match self.durability {
            DurabilityMode::Ephemeral => Ok(()),
            DurabilityMode::SyncArchive => {
                self.pending_archive.push_back(record);
                self.flush_archive_prefix()?;
                Ok(())
            }
            DurabilityMode::AsyncArchive => {
                self.pending_archive.push_back(record);
                if require_barrier {
                    // Mandatory contiguous off-machine prefix barrier for zero-replica
                    // writes, identity doors, deletion, and effects (LLP 5000.005 D1).
                    self.flush_archive_prefix()?;
                }
                Ok(())
            }
        }
    }

    /// Seal a provider refresh token using ChaCha20-Poly1305 AEAD bound to `(account_id, provider)`.
    fn seal_token(
        &self,
        account_id: &str,
        provider: &str,
        raw: &str,
    ) -> Result<String, ServerError> {
        seal_aead(&self.sealing_key, account_id, provider, raw).map_err(ServerError::Internal)
    }

    fn unseal_token(
        &self,
        account_id: &str,
        provider: &str,
        sealed: &str,
    ) -> Result<String, ServerError> {
        unseal_aead(&self.sealing_key, account_id, provider, sealed).map_err(ServerError::Internal)
    }

    fn installation_tombstone_digest(&self, inst: &Installation) -> String {
        let mut input = Vec::with_capacity(48);
        input.extend_from_slice(inst);
        input.extend_from_slice(&self.tombstone_pepper);
        hex_encode(&sha256(&input))
    }

    fn mint_random_hex(n_bytes: usize) -> Result<String, ServerError> {
        let mut buf = vec![0u8; n_bytes];
        getrandom::fill(&mut buf).map_err(|e| ServerError::Internal(e.to_string()))?;
        Ok(hex_encode(&buf))
    }

    /// Resolve a bearer session token, distinguishing deleted accounts cleanly.
    pub fn resolve_session(&self, token: &str, now_ms: i64) -> Result<String, ServerError> {
        let digest = hex_encode(&sha256(token.as_bytes()));
        let row: Option<(String, i64, i64, i64)> = self
            .conn
            .query_row(
                "SELECT account_id, auth_epoch, expires_at, revoked FROM sb6_sessions WHERE token_digest = ?1",
                params![digest],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let Some((account_id, sess_epoch, expires_at, revoked)) = row else {
            return Err(ServerError::Auth("unknown session".into()));
        };
        let acct: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT status, auth_epoch FROM sb6_accounts WHERE account_id = ?1",
                params![account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let Some((status, acct_epoch)) = acct else {
            return Err(ServerError::Auth("account missing".into()));
        };
        if status == "deleted" {
            return Err(ServerError::AccountDeleted);
        }
        if status != "active" || revoked != 0 || sess_epoch != acct_epoch || expires_at <= now_ms {
            return Err(ServerError::Auth("session revoked or expired".into()));
        }
        Ok(account_id)
    }

    /// Transactional identity door: resolve existing `(provider, subject)` or create
    /// a new account, seal any Apple revocation token, mint a session, and flush through
    /// the contiguous off-machine durability barrier before returning!
    pub fn resolve_or_create_by_identity(
        &mut self,
        provider: &str,
        subject: &str,
        refresh_token: Option<&str>,
        now_ms: i64,
    ) -> Result<SessionIssued, ServerError> {
        let token = format!("sb6s_{}", Self::mint_random_hex(24)?);
        let token_digest = hex_encode(&sha256(token.as_bytes()));
        let expires_at = now_ms + 30 * 86_400_000;
        let new_acct_id = format!("acct:{}", Self::mint_random_hex(12)?);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let (incarnation, cur_pos): (i64, i64) = tx
            .query_row(
                "SELECT incarnation, position FROM sb6_meta WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let next_pos = (cur_pos as u64) + 1;

        let existing: Option<String> = tx
            .query_row(
                "SELECT account_id FROM sb6_identities WHERE provider = ?1 AND subject = ?2",
                params![provider, subject],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| ServerError::Internal(e.to_string()))?;

        let mut changes = Vec::new();
        let (account_id, auth_epoch, is_new_account) = match existing {
            Some(aid) => {
                let (status, epoch): (String, i64) = tx
                    .query_row(
                        "SELECT status, auth_epoch FROM sb6_accounts WHERE account_id = ?1",
                        params![aid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| ServerError::Internal(e.to_string()))?;
                if status != "active" {
                    return Err(ServerError::AccountDeleted);
                }
                (aid, epoch as u64, false)
            }
            None => {
                tx.execute(
                    "INSERT INTO sb6_accounts (account_id, kind, status, auth_epoch, deleted_at)
                     VALUES (?1, 'standard', 'active', 1, NULL)",
                    params![new_acct_id],
                )
                .map_err(|e| ServerError::Internal(e.to_string()))?;
                tx.execute(
                    "INSERT INTO sb6_identities (provider, subject, account_id) VALUES (?1, ?2, ?3)",
                    params![provider, subject, new_acct_id],
                )
                .map_err(|e| ServerError::Internal(e.to_string()))?;
                changes.push(LogicalChange::AccountState {
                    account_id: new_acct_id.clone(),
                    kind: "standard".into(),
                    status: "active".into(),
                    auth_epoch: 1,
                    deleted_at: None,
                });
                changes.push(LogicalChange::IdentityLink {
                    provider: provider.to_owned(),
                    subject: subject.to_owned(),
                    account_id: new_acct_id.clone(),
                });
                (new_acct_id, 1, true)
            }
        };

        if let Some(raw_tok) = refresh_token {
            let sealed_tok = seal_aead(&self.sealing_key, &account_id, provider, raw_tok)
                .map_err(ServerError::Internal)?;
            tx.execute(
                "INSERT INTO sb6_revocation_tokens (account_id, provider, sealed_token)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(account_id, provider) DO UPDATE SET sealed_token = excluded.sealed_token",
                params![account_id, provider, sealed_tok],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        }

        tx.execute(
            "INSERT INTO sb6_sessions (token_digest, account_id, auth_epoch, expires_at, revoked)
             VALUES (?1, ?2, ?3, ?4, 0)",
            params![token_digest, account_id, auth_epoch as i64, expires_at],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.execute(
            "UPDATE sb6_meta SET position = ?1 WHERE id = 1",
            params![next_pos as i64],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;

        changes.push(LogicalChange::SessionPut {
            token_digest,
            account_id: account_id.clone(),
            auth_epoch,
            expires_at,
        });
        let rec = LogicalLogRecord::build(incarnation as u64, next_pos, false, changes);
        self.record_logical(rec, true)?;

        Ok(SessionIssued {
            account_id,
            token,
            incarnation: incarnation as u64,
            is_new_account,
        })
    }

    /// Mint an explicit server-side guest (optional; upgraded in place on `link_identity`).
    pub fn mint_guest_session(&mut self, now_ms: i64) -> Result<SessionIssued, ServerError> {
        let token = format!("sb6g_{}", Self::mint_random_hex(24)?);
        let token_digest = hex_encode(&sha256(token.as_bytes()));
        let expires_at = now_ms + 30 * 86_400_000;
        let account_id = format!("guest:{}", Self::mint_random_hex(12)?);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let (incarnation, cur_pos): (i64, i64) = tx
            .query_row(
                "SELECT incarnation, position FROM sb6_meta WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let next_pos = (cur_pos as u64) + 1;
        tx.execute(
            "INSERT INTO sb6_accounts (account_id, kind, status, auth_epoch, deleted_at)
             VALUES (?1, 'guest', 'active', 1, NULL)",
            params![account_id],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.execute(
            "INSERT INTO sb6_sessions (token_digest, account_id, auth_epoch, expires_at, revoked)
             VALUES (?1, ?2, 1, ?3, 0)",
            params![token_digest, account_id, expires_at],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.execute(
            "UPDATE sb6_meta SET position = ?1 WHERE id = 1",
            params![next_pos as i64],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;

        let rec = LogicalLogRecord::build(
            incarnation as u64,
            next_pos,
            false,
            vec![
                LogicalChange::AccountState {
                    account_id: account_id.clone(),
                    kind: "guest".into(),
                    status: "active".into(),
                    auth_epoch: 1,
                    deleted_at: None,
                },
                LogicalChange::SessionPut {
                    token_digest,
                    account_id: account_id.clone(),
                    auth_epoch: 1,
                    expires_at,
                },
            ],
        );
        self.record_logical(rec, true)?;

        Ok(SessionIssued {
            account_id,
            token,
            incarnation: incarnation as u64,
            is_new_account: true,
        })
    }

    /// Atomic provider linking door: binds `(provider, subject)` to `caller_account`,
    /// upgrading a `guest` in place (preserving `account_id`), or refusing with
    /// `ServerError::IdentityClaimed` leaving both accounts untouched!
    pub fn link_identity(
        &mut self,
        caller_account: &str,
        provider: &str,
        subject: &str,
        refresh_token: Option<&str>,
    ) -> Result<(), ServerError> {
        let sealed = match refresh_token {
            Some(t) => Some(self.seal_token(caller_account, provider, t)?),
            None => None,
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let (incarnation, cur_pos): (i64, i64) = tx
            .query_row(
                "SELECT incarnation, position FROM sb6_meta WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;

        let owner: Option<String> = tx
            .query_row(
                "SELECT account_id FROM sb6_identities WHERE provider = ?1 AND subject = ?2",
                params![provider, subject],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| ServerError::Internal(e.to_string()))?;

        if let Some(ref existing_owner) = owner
            && existing_owner != caller_account
        {
            return Err(ServerError::IdentityClaimed);
        }

        let (kind, status, auth_epoch): (String, String, i64) = tx
            .query_row(
                "SELECT kind, status, auth_epoch FROM sb6_accounts WHERE account_id = ?1",
                params![caller_account],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        if status != "active" {
            return Err(ServerError::AccountDeleted);
        }

        let next_pos = (cur_pos as u64) + 1;
        let mut changes = Vec::new();
        if owner.is_none() {
            tx.execute(
                "INSERT INTO sb6_identities (provider, subject, account_id) VALUES (?1, ?2, ?3)",
                params![provider, subject, caller_account],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
            changes.push(LogicalChange::IdentityLink {
                provider: provider.to_owned(),
                subject: subject.to_owned(),
                account_id: caller_account.to_owned(),
            });
        }
        if kind == "guest" {
            tx.execute(
                "UPDATE sb6_accounts SET kind = 'standard' WHERE account_id = ?1",
                params![caller_account],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
            changes.push(LogicalChange::AccountState {
                account_id: caller_account.to_owned(),
                kind: "standard".into(),
                status: "active".into(),
                auth_epoch: auth_epoch as u64,
                deleted_at: None,
            });
        }
        if let Some(ref sealed_tok) = sealed {
            tx.execute(
                "INSERT INTO sb6_revocation_tokens (account_id, provider, sealed_token)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(account_id, provider) DO UPDATE SET sealed_token = excluded.sealed_token",
                params![caller_account, provider, sealed_tok],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        }
        tx.execute(
            "UPDATE sb6_meta SET position = ?1 WHERE id = 1",
            params![next_pos as i64],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;

        let rec = LogicalLogRecord::build(incarnation as u64, next_pos, false, changes);
        self.record_logical(rec, true)?;
        Ok(())
    }

    pub fn revoke_session(&mut self, token: &str) -> Result<(), ServerError> {
        let token_digest = hex_encode(&sha256(token.as_bytes()));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let (incarnation, cur_pos): (i64, i64) = tx
            .query_row(
                "SELECT incarnation, position FROM sb6_meta WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let next_pos = (cur_pos as u64) + 1;
        tx.execute(
            "UPDATE sb6_sessions SET revoked = 1 WHERE token_digest = ?1",
            params![token_digest],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.execute(
            "UPDATE sb6_meta SET position = ?1 WHERE id = 1",
            params![next_pos as i64],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;

        let rec = LogicalLogRecord::build(
            incarnation as u64,
            next_pos,
            true,
            vec![LogicalChange::SessionRevoke { token_digest }],
        );
        self.record_logical(rec, true)?;
        Ok(())
    }

    /// Add a shared-partition membership (used to test co-owner deletion safety!).
    pub fn add_shared_member(
        &mut self,
        partition_id: &str,
        account_id: &str,
        role: &str,
    ) -> Result<(), ServerError> {
        let status: Option<String> = self
            .conn
            .query_row(
                "SELECT status FROM sb6_accounts WHERE account_id = ?1",
                params![account_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        if status.as_deref() != Some("active") {
            return Err(ServerError::Forbidden(
                "cannot grant shared membership to a deleting or deleted account".into(),
            ));
        }
        self.conn
            .execute(
                "INSERT INTO sb6_shared_memberships (partition_id, account_id, role)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(partition_id, account_id) DO UPDATE SET role = excluded.role",
                params![partition_id, account_id, role],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        Ok(())
    }

    /// Two-phase `deleting` -> `deleted` co-owner-safe account deletion door
    /// (LLP 5000.003 D3, preserving LLP 5000 §2.3's last-owner invariant under
    /// concurrent co-owner deletion, and waiting on the contiguous off-machine
    /// durability prefix before returning!).
    // @ref LLP 5000.003#d3-o1-bounded-account-deletion-fence-resumable-cleanup-and-account_deleted-promise — two-phase deleting -> deleted co-owner-safe deletion
    pub fn delete_account(
        &mut self,
        account_id: &str,
        close_owned_shared_groups: bool,
        now_ms: i64,
    ) -> Result<(), ServerError> {
        // Phase 1: enter `deleting` (O(1) transaction fencing new shared grants & sessions).
        {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            let row: Option<(String, i64)> = tx
                .query_row(
                    "SELECT status, auth_epoch FROM sb6_accounts WHERE account_id = ?1",
                    params![account_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            let Some((status, epoch)) = row else {
                return Err(ServerError::AccountDeleted);
            };
            if status == "deleted" {
                return Err(ServerError::AccountDeleted);
            }
            tx.execute(
                "UPDATE sb6_accounts SET status = 'deleting', auth_epoch = ?1 WHERE account_id = ?2",
                params![epoch + 1, account_id],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
            tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;
        }

        // Phase 2: serialized bounded shared-membership resolution.
        // Crucially, co-owners in `deleting` or `deleted` NEVER count as surviving owners!
        let mut blocking = Vec::new();
        {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            let mut stmt = tx
                .prepare("SELECT partition_id, role FROM sb6_shared_memberships WHERE account_id = ?1")
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            let memberships: Vec<(String, String)> = stmt
                .query_map(params![account_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| ServerError::Internal(e.to_string()))?
                .collect::<Result<_, _>>()
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            drop(stmt);

            for (part_id, role) in &memberships {
                if role == "owner" {
                    let other_members: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM sb6_shared_memberships m
                             JOIN sb6_accounts a ON a.account_id = m.account_id
                             WHERE m.partition_id = ?1 AND m.account_id != ?2 AND a.status = 'active'",
                            params![part_id, account_id],
                            |r| r.get(0),
                        )
                        .map_err(|e| ServerError::Internal(e.to_string()))?;
                    let other_active_owners: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM sb6_shared_memberships m
                             JOIN sb6_accounts a ON a.account_id = m.account_id
                             WHERE m.partition_id = ?1 AND m.account_id != ?2
                               AND m.role = 'owner' AND a.status = 'active'",
                            params![part_id, account_id],
                            |r| r.get(0),
                        )
                        .map_err(|e| ServerError::Internal(e.to_string()))?;
                    if other_members > 0 && other_active_owners == 0 && !close_owned_shared_groups {
                        blocking.push(part_id.clone());
                    }
                }
            }

            if !blocking.is_empty() {
                // Revert cleanly to `active` so caller can transfer ownership first!
                tx.execute(
                    "UPDATE sb6_accounts SET status = 'active' WHERE account_id = ?1",
                    params![account_id],
                )
                .map_err(|e| ServerError::Internal(e.to_string()))?;
                tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;
                return Err(ServerError::SoleOwnerTransferRequired {
                    blocking_partitions: blocking,
                });
            }

            // Depart/close resolved shared partitions cleanly.
            for (part_id, role) in memberships {
                if role == "owner" && close_owned_shared_groups {
                    tx.execute(
                        "DELETE FROM sb6_shared_memberships WHERE partition_id = ?1",
                        params![part_id],
                    )
                    .map_err(|e| ServerError::Internal(e.to_string()))?;
                } else {
                    tx.execute(
                        "DELETE FROM sb6_shared_memberships WHERE partition_id = ?1 AND account_id = ?2",
                        params![part_id, account_id],
                    )
                    .map_err(|e| ServerError::Internal(e.to_string()))?;
                }
            }
            tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;
        }

        // Phase 3: terminal O(1) deletion fence at P_del + durable revocation effects
        // + keyed installation tombstones + personal partition erasure.
        let tombstone_pepper = self.tombstone_pepper;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let (incarnation, cur_pos): (i64, i64) = tx
            .query_row(
                "SELECT incarnation, position FROM sb6_meta WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let next_pos = (cur_pos as u64) + 1;

        let (kind, auth_epoch): (String, i64) = tx
            .query_row(
                "SELECT kind, auth_epoch FROM sb6_accounts WHERE account_id = ?1",
                params![account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let new_epoch = (auth_epoch as u64) + 1;

        tx.execute(
            "UPDATE sb6_accounts SET status = 'deleted', auth_epoch = ?1, deleted_at = ?2 WHERE account_id = ?3",
            params![new_epoch as i64, now_ms, account_id],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.execute(
            "DELETE FROM sb6_identities WHERE account_id = ?1",
            params![account_id],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.execute(
            "UPDATE sb6_sessions SET revoked = 1 WHERE account_id = ?1",
            params![account_id],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;

        let mut changes = vec![
            LogicalChange::AccountState {
                account_id: account_id.to_owned(),
                kind,
                status: "deleted".into(),
                auth_epoch: new_epoch,
                deleted_at: Some(now_ms),
            },
            LogicalChange::IdentityUnlinkAccount {
                account_id: account_id.to_owned(),
            },
        ];

        // Record keyed deletion tombstones for every installation of this account, then purge them.
        let mut istmt = tx
            .prepare("SELECT installation_hex FROM sb6_installations WHERE account_id = ?1")
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let inst_hexes: Vec<String> = istmt
            .query_map(params![account_id], |r| r.get(0))
            .map_err(|e| ServerError::Internal(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        drop(istmt);

        for ihex in inst_hexes {
            if let Some(raw) = snapback6_wire::hex_decode(&ihex)
                && let Ok(arr) = <[u8; 16]>::try_from(raw)
            {
                let mut input = Vec::with_capacity(48);
                input.extend_from_slice(&arr);
                input.extend_from_slice(&tombstone_pepper);
                let digest = hex_encode(&sha256(&input));
                tx.execute(
                    "INSERT OR REPLACE INTO sb6_deletion_tombstones (installation_digest, account_id, deleted_at)
                     VALUES (?1, ?2, ?3)",
                    params![digest, account_id, now_ms],
                )
                .map_err(|e| ServerError::Internal(e.to_string()))?;
                changes.push(LogicalChange::DeletionTombstone {
                    installation_digest: digest,
                    account_id: account_id.to_owned(),
                    deleted_at: now_ms,
                });
            }
            tx.execute(
                "DELETE FROM sb6_verdicts WHERE installation_hex = ?1",
                params![ihex],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
            tx.execute(
                "DELETE FROM sb6_installations WHERE installation_hex = ?1",
                params![ihex],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        }

        // Move sealed provider revocation tokens into durable effect records and scrub source table.
        let mut rstmt = tx
            .prepare("SELECT provider, sealed_token FROM sb6_revocation_tokens WHERE account_id = ?1")
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let rev_tokens: Vec<(String, String)> = rstmt
            .query_map(params![account_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| ServerError::Internal(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        drop(rstmt);

        for (provider, sealed_token) in rev_tokens {
            let effect_id = format!("rev:{account_id}:{provider}:{next_pos}");
            tx.execute(
                "INSERT INTO sb6_revocation_effects
                 (effect_id, account_id, provider, sealed_token, delivered, decision_pos, lease_until, attempts)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, 0, 0)",
                params![effect_id, account_id, provider, sealed_token, next_pos as i64],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
            changes.push(LogicalChange::RevocationEffectQueued {
                effect_id,
                account_id: account_id.to_owned(),
                provider,
                sealed_token,
            });
        }
        tx.execute(
            "DELETE FROM sb6_revocation_tokens WHERE account_id = ?1",
            params![account_id],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;

        // Reclaim account-owned rows (`partition_key = account_id`).
        let mut row_stmt = tx
            .prepare("SELECT collection, row_key FROM sb6_rows WHERE partition_key = ?1")
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let owned_rows: Vec<(String, String)> = row_stmt
            .query_map(params![account_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| ServerError::Internal(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        drop(row_stmt);

        for (c, k) in owned_rows {
            tx.execute(
                "DELETE FROM sb6_rows WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                params![account_id, c, k],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
            changes.push(LogicalChange::RowDelete {
                partition: account_id.to_owned(),
                collection: c,
                key: k,
                position: next_pos,
            });
        }

        tx.execute(
            "UPDATE sb6_meta SET position = ?1 WHERE id = 1",
            params![next_pos as i64],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;

        // Mandatory contiguous off-machine prefix barrier before returning HTTP 200!
        let rec = LogicalLogRecord::build(incarnation as u64, next_pos, true, changes);
        self.record_logical(rec, true)?;
        Ok(())
    }

    /// Phase 1 of two-phase durable revocation delivery (`LLP 5000.007 D5.2`):
    /// leases pending revocation effects strictly where `decision_pos <= effective_gate_pos`
    /// and `lease_until <= now_ms`, keeping `sealed_token` intact until `ack_revocation_effect`!
    pub fn lease_revocation_effects(
        &mut self,
        now_ms: i64,
        lease_ms: i64,
    ) -> Result<Vec<RevocationEffect>, ServerError> {
        let gate = self.effective_gate_pos() as i64;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT effect_id, account_id, provider, sealed_token
                 FROM sb6_revocation_effects
                 WHERE delivered = 0 AND decision_pos <= ?1 AND lease_until <= ?2
                 ORDER BY effect_id",
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let rows: Vec<(String, String, String, String)> = stmt
            .query_map(params![gate, now_ms], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(|e| ServerError::Internal(e.to_string()))?
            .collect::<Result<_, _>>()
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        drop(stmt);

        let mut effects = Vec::new();
        let now_secs = (now_ms / 1_000).max(0);
        let new_lease = now_ms.saturating_add(lease_ms.max(1));
        for (effect_id, account_id, provider, sealed_token) in rows {
            let refresh_token = self.unseal_token(&account_id, &provider, &sealed_token)?;
            let apple_jwt = if provider == "apple" {
                Some(self.apple_signer.sign_client_secret(now_secs, 300))
            } else {
                None
            };
            self.conn
                .execute(
                    "UPDATE sb6_revocation_effects
                     SET lease_until = ?1, attempts = attempts + 1
                     WHERE effect_id = ?2",
                    params![new_lease, effect_id],
                )
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            effects.push(RevocationEffect {
                effect_id,
                account_id,
                provider,
                refresh_token,
                apple_client_secret_jwt: apple_jwt,
            });
        }
        Ok(effects)
    }

    /// Phase 2 of two-phase durable revocation delivery (`LLP 5000.007 D5.2`):
    /// marks `delivered = 1` and scrubs `sealed_token = ''` strictly AFTER external delivery succeeds!
    pub fn ack_revocation_effect(&mut self, effect_id: &str) -> Result<(), ServerError> {
        self.conn
            .execute(
                "UPDATE sb6_revocation_effects SET delivered = 1, sealed_token = '' WHERE effect_id = ?1",
                params![effect_id],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        Ok(())
    }

    /// Convenience single-step drain for tests/callers that handle delivery synchronously
    /// immediately; production workers MUST use `lease_revocation_effects` + `ack_revocation_effect`.
    pub fn drain_revocation_effects(&mut self) -> Result<Vec<RevocationEffect>, ServerError> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let effects = self.lease_revocation_effects(now_ms, 60_000)?;
        for eff in &effects {
            self.ack_revocation_effect(&eff.effect_id)?;
        }
        Ok(effects)
    }

    pub fn register_installation(
        &mut self,
        account_id: &str,
        installation: Installation,
    ) -> Result<u64, ServerError> {
        let ihex = hex_encode(&installation);
        let inc = self.incarnation();
        let genesis = genesis_chain(&installation, inc);
        self.conn
            .execute(
                "INSERT OR IGNORE INTO sb6_installations (installation_hex, account_id, frontier, acknowledged, chain)
                 VALUES (?1, ?2, 0, 0, ?3)",
                params![ihex, account_id, genesis.as_slice()],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        Ok(inc)
    }

    /// Service-seat write into an `Everyone` / `ServiceOnly` collection (e.g. publishing
    /// monthly daily puzzles). Because `ServiceClient` is zero-replica with no P13 device
    /// replayer, this ALWAYS waits on the contiguous off-machine archive barrier before returning!
    // @ref LLP 5000.005#d1-unified-off-machine-archive--live-snapshots-compliance-barriers-and-p9p11-amendments-amending-llp-5000-102--llp-5000000 — zero-replica service writes wait on contiguous prefix barrier
    pub fn service_put_row(
        &mut self,
        collection: &str,
        key: &str,
        row: &Row,
    ) -> Result<u64, ServerError> {
        let Some((_, group, _)) = self.schema.find_collection(collection) else {
            return Err(ServerError::InvalidInput(format!(
                "unknown collection `{collection}`"
            )));
        };
        if group.audience != Audience::Everyone {
            return Err(ServerError::Forbidden(
                "service_put_row targets Everyone editorial collections".into(),
            ));
        }
        let op = Operation::Put {
            collection: collection.to_owned(),
            key: key.to_owned(),
            row: row.clone(),
        };
        self.schema
            .admit_operation(&op, true)
            .map_err(|r| ServerError::InvalidInput(format!("schema refused op reason {r}")))?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let (incarnation, cur_pos): (i64, i64) = tx
            .query_row(
                "SELECT incarnation, position FROM sb6_meta WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let next_pos = (cur_pos as u64) + 1;
        let encoded = row.encode();
        tx.execute(
            "INSERT INTO sb6_rows (partition_key, collection, row_key, value, updated_pos)
             VALUES ('everyone', ?1, ?2, ?3, ?4)
             ON CONFLICT(partition_key, collection, row_key)
             DO UPDATE SET value = excluded.value, updated_pos = excluded.updated_pos",
            params![collection, key, encoded, next_pos as i64],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.execute(
            "UPDATE sb6_meta SET position = ?1 WHERE id = 1",
            params![next_pos as i64],
        )
        .map_err(|e| ServerError::Internal(e.to_string()))?;
        tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;

        let rec = LogicalLogRecord::build(
            incarnation as u64,
            next_pos,
            false,
            vec![LogicalChange::RowPut {
                partition: "everyone".into(),
                collection: collection.to_owned(),
                key: key.to_owned(),
                value: encoded,
                position: next_pos,
            }],
        );
        self.record_logical(rec, true)?;
        Ok(next_pos)
    }

    /// Execute a declared `public` §3.7 read function over a hard-fenced `ScopedReadSnapshot`.
    pub fn run_public_read<T, F>(&self, fn_name: &str, f: F) -> Result<T, ServerError>
    where
        F: FnOnce(&ScopedReadSnapshot<'_>) -> Result<T, ServerError>,
    {
        let Some(spec) = self.schema.read_functions.get(fn_name) else {
            return Err(ServerError::InvalidInput(format!(
                "unknown read function `{fn_name}`"
            )));
        };
        if spec.audience != FunctionAudience::Public {
            return Err(ServerError::Forbidden(format!(
                "function `{fn_name}` is not public"
            )));
        }
        let snap = ScopedReadSnapshot {
            conn: &self.conn,
            schema: &self.schema,
            allowed_groups: spec.reads_groups.clone(),
        };
        f(&snap)
    }

    /// Live non-blocking `VACUUM INTO` snapshot backup while serving.
    pub fn backup_online(&self, dest_path: &Path) -> Result<BackupManifest, ServerError> {
        backup_online(&self.conn, dest_path).map_err(ServerError::Internal)
    }

    /// Decide a binary `SyncRequest` for an authenticated account (or refuse with
    /// `ACCOUNT_DELETED` / `UPDATE_REQUIRED`).
    pub fn handle_sync(&mut self, account_id: &str, req: &SyncRequest) -> Result<SyncReply, ServerError> {
        // 1. Check keyed deletion tombstone first (even if installation was purged!).
        let tomb_digest = self.installation_tombstone_digest(&req.installation);
        let has_tombstone: Option<String> = self
            .conn
            .query_row(
                "SELECT account_id FROM sb6_deletion_tombstones WHERE installation_digest = ?1",
                params![tomb_digest],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        if has_tombstone.is_some() {
            return Ok(SyncReply::Refusal(WireRefusal::AccountDeleted));
        }

        // 2. Check client schema/protocol/build compatibility (`UPDATE_REQUIRED` / `FAMILY_RETIRED`).
        if req.version.schema_family < self.compat.min_schema_family {
            return Ok(SyncReply::Refusal(WireRefusal::FamilyRetired {
                min_schema_family: self.compat.min_schema_family,
            }));
        }
        if let Err(info) = self.check_client_version(&req.version) {
            return Ok(SyncReply::Refusal(WireRefusal::UpdateRequired(info)));
        }

        // 3. Check incarnation & registered installation.
        let current_inc = self.incarnation();
        if req.incarnation != current_inc {
            return Ok(SyncReply::Refusal(WireRefusal::WrongPeer));
        }
        let ihex = hex_encode(&req.installation);
        let inst_row: Option<(String, i64, i64, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT account_id, frontier, acknowledged, chain FROM sb6_installations WHERE installation_hex = ?1",
                params![ihex],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let Some((inst_acct, frontier_i, ack_i, chain_vec)) = inst_row else {
            return Ok(SyncReply::Refusal(WireRefusal::WrongPeer));
        };
        if inst_acct != account_id {
            return Ok(SyncReply::Refusal(WireRefusal::WrongPeer));
        }
        let mut frontier = frontier_i as u64;
        let mut chain: [u8; 32] = chain_vec
            .try_into()
            .map_err(|_| ServerError::Internal("corrupt chain".into()))?;
        let cur_pos = self.position();
        if req.base > cur_pos || req.acknowledged > frontier || req.actions.len() > self.limits.run as usize {
            return Ok(SyncReply::Refusal(WireRefusal::WrongBase));
        }
        if req.first_number > frontier + 1 {
            return Ok(SyncReply::Response(SyncResponse {
                kind: ResponseKind::Gap,
                incarnation: current_inc,
                installation: req.installation,
                base: req.base,
                position: cur_pos,
                durable_position: self.durable_position(),
                frontier,
                acknowledged: ack_i as u64,
                chain,
                images: vec![],
                outcomes: vec![],
            }));
        }

        // 4. Execute undecided actions in order inside one deciding SQLite transaction per action
        //    (tracking logical write-set records per position!).
        let mut new_records: Vec<LogicalLogRecord> = Vec::new();
        let mut outcomes: Vec<ActionOutcome> = Vec::new();

        for (idx, act) in req.actions.iter().enumerate() {
            let num = req.first_number + idx as u64;
            if num <= frontier {
                // Already decided: return stored verdict idempotently.
                let vrow: Option<(i64, i64, i64)> = self
                    .conn
                    .query_row(
                        "SELECT accepted, reason, decision_pos FROM sb6_verdicts
                         WHERE installation_hex = ?1 AND action_number = ?2",
                        params![ihex, num as i64],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| ServerError::Internal(e.to_string()))?;
                if let Some((accepted, reason, pos)) = vrow {
                    let verdict = if accepted != 0 {
                        Verdict::Accepted { position: pos as u64 }
                    } else {
                        Verdict::Refused {
                            reason: reason as u8,
                            position: pos as u64,
                        }
                    };
                    outcomes.push(ActionOutcome { number: num, verdict });
                }
                continue;
            }

            let next_c = next_chain(&chain, &act.salt, &act.op_bytes);
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            let pos_now: i64 = tx
                .query_row("SELECT position FROM sb6_meta WHERE id = 1", [], |r| r.get(0))
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            let next_pos = (pos_now as u64) + 1;

            let mut changes = Vec::new();
            let verdict = match Operation::decode(&act.op_bytes) {
                Err(_) => Verdict::Refused {
                    reason: snapback6_wire::reason::MALFORMED,
                    position: next_pos,
                },
                Ok(op) => match self.schema.admit_operation(&op, false) {
                    Err(r) => Verdict::Refused {
                        reason: r,
                        position: next_pos,
                    },
                    Ok(()) => {
                        let existing_bytes: Option<Vec<u8>> = tx
                            .query_row(
                                "SELECT value FROM sb6_rows
                                 WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                                params![account_id, op.collection(), op.key()],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| ServerError::Internal(e.to_string()))?;
                        let mut current_row = match existing_bytes {
                            Some(b) => Some(
                                Row::decode(&b)
                                    .map_err(|_| ServerError::Internal("corrupt row".into()))?,
                            ),
                            None => None,
                        };
                        match op.apply(&mut current_row) {
                            Err(r) => Verdict::Refused {
                                reason: r,
                                position: next_pos,
                            },
                            Ok(changed) => {
                                if changed {
                                    match current_row {
                                        Some(r) => {
                                            let enc = r.encode();
                                            tx.execute(
                                                "INSERT INTO sb6_rows (partition_key, collection, row_key, value, updated_pos)
                                                 VALUES (?1, ?2, ?3, ?4, ?5)
                                                 ON CONFLICT(partition_key, collection, row_key)
                                                 DO UPDATE SET value = excluded.value, updated_pos = excluded.updated_pos",
                                                params![account_id, op.collection(), op.key(), enc, next_pos as i64],
                                            )
                                            .map_err(|e| ServerError::Internal(e.to_string()))?;
                                            changes.push(LogicalChange::RowPut {
                                                partition: account_id.to_owned(),
                                                collection: op.collection().to_owned(),
                                                key: op.key().to_owned(),
                                                value: enc,
                                                position: next_pos,
                                            });
                                        }
                                        None => {
                                            tx.execute(
                                                "DELETE FROM sb6_rows
                                                 WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                                                params![account_id, op.collection(), op.key()],
                                            )
                                            .map_err(|e| ServerError::Internal(e.to_string()))?;
                                            tx.execute(
                                                "INSERT INTO sb6_gone (partition_key, collection, row_key, gone_pos)
                                                 VALUES (?1, ?2, ?3, ?4)
                                                 ON CONFLICT(partition_key, collection, row_key)
                                                 DO UPDATE SET gone_pos = excluded.gone_pos",
                                                params![account_id, op.collection(), op.key(), next_pos as i64],
                                            )
                                            .map_err(|e| ServerError::Internal(e.to_string()))?;
                                            changes.push(LogicalChange::RowDelete {
                                                partition: account_id.to_owned(),
                                                collection: op.collection().to_owned(),
                                                key: op.key().to_owned(),
                                                position: next_pos,
                                            });
                                        }
                                    }
                                }
                                Verdict::Accepted { position: next_pos }
                            }
                        }
                    }
                },
            };

            let (acc_i, reason_i, dpos) = match verdict {
                Verdict::Accepted { position } => (1i64, 0i64, position as i64),
                Verdict::Refused { reason, position } => (0i64, reason as i64, position as i64),
            };
            tx.execute(
                "INSERT INTO sb6_verdicts (installation_hex, action_number, accepted, reason, decision_pos, chain)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![ihex, num as i64, acc_i, reason_i, dpos, next_c.as_slice()],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
            tx.execute(
                "UPDATE sb6_installations SET frontier = ?1, acknowledged = ?2, chain = ?3
                 WHERE installation_hex = ?4",
                params![num as i64, req.acknowledged as i64, next_c.as_slice(), ihex],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
            tx.execute(
                "UPDATE sb6_meta SET position = ?1 WHERE id = 1",
                params![next_pos as i64],
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
            tx.commit().map_err(|e| ServerError::Internal(e.to_string()))?;

            frontier = num;
            chain = next_c;
            outcomes.push(ActionOutcome { number: num, verdict });
            new_records.push(LogicalLogRecord::build(current_inc, next_pos, false, changes));
        }

        for rec in new_records {
            // Installation sync actions may lag `D` in `AsyncArchive` (replayed by P13),
            // and wait for `D` in `SyncArchive`.
            self.record_logical(rec, false)?;
        }

        // 5. Read delta images for this account since `req.base` at one snapshot!
        let final_pos = self.position();
        let final_d = self.durable_position();
        let kind = if req.base == 0 {
            ResponseKind::Whole
        } else {
            ResponseKind::Delta
        };
        let mut images = Vec::new();
        let mut rstmt = self
            .conn
            .prepare(
                "SELECT collection, row_key, value FROM sb6_rows
                 WHERE partition_key = ?1 AND updated_pos > ?2
                 ORDER BY collection, row_key",
            )
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        let mut rows = rstmt
            .query(params![account_id, req.base as i64])
            .map_err(|e| ServerError::Internal(e.to_string()))?;
        while let Some(r) = rows.next().map_err(|e| ServerError::Internal(e.to_string()))? {
            images.push(RowImage {
                collection: r.get(0).map_err(|e| ServerError::Internal(e.to_string()))?,
                key: r.get(1).map_err(|e| ServerError::Internal(e.to_string()))?,
                value: Some(r.get(2).map_err(|e| ServerError::Internal(e.to_string()))?),
            });
        }
        drop(rows);
        drop(rstmt);

        if req.base > 0 {
            let mut gstmt = self
                .conn
                .prepare(
                    "SELECT collection, row_key FROM sb6_gone
                     WHERE partition_key = ?1 AND gone_pos > ?2
                     ORDER BY collection, row_key",
                )
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            let mut grows = gstmt
                .query(params![account_id, req.base as i64])
                .map_err(|e| ServerError::Internal(e.to_string()))?;
            while let Some(r) = grows.next().map_err(|e| ServerError::Internal(e.to_string()))? {
                images.push(RowImage {
                    collection: r.get(0).map_err(|e| ServerError::Internal(e.to_string()))?,
                    key: r.get(1).map_err(|e| ServerError::Internal(e.to_string()))?,
                    value: None,
                });
            }
        }

        Ok(SyncReply::Response(SyncResponse {
            kind,
            incarnation: current_inc,
            installation: req.installation,
            base: req.base,
            position: final_pos,
            durable_position: final_d,
            frontier,
            acknowledged: req.acknowledged,
            chain,
            images,
            outcomes,
        }))
    }
}
