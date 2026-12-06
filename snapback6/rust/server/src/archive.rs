//! Logical position-ordered write-set archive, live non-blocking `VACUUM INTO`
//! online backups, and safe restore with new incarnation and erasure-log replay.

// @ref LLP 5000.005#d1-unified-off-machine-archive--live-snapshots-compliance-barriers-and-p9p11-amendments-amending-llp-5000-102--llp-5000000 — logical write-set archive composing with VACUUM INTO base
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use snapback6_wire::{hex_encode, sha256};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DurabilityMode {
    /// Dev only: `D = 0`, no off-machine archive.
    Ephemeral,
    /// Recovery-point mode: installation sync may return ahead of `D`, while every
    /// zero-replica write (service writes, identity doors, deletion, effects) waits
    /// on the contiguous off-machine logical log prefix before returning HTTP 200.
    AsyncArchive,
    /// High-assurance mode: every decision waits on the contiguous off-machine prefix (`D = C`).
    SyncArchive,
}

/// One net key-value mutation inside a committed position's logical write set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogicalChange {
    RowPut {
        partition: String,
        collection: String,
        key: String,
        value: Vec<u8>,
        position: u64,
    },
    RowDelete {
        partition: String,
        collection: String,
        key: String,
        position: u64,
    },
    AccountState {
        account_id: String,
        kind: String,
        status: String,
        auth_epoch: u64,
        deleted_at: Option<i64>,
    },
    IdentityLink {
        provider: String,
        subject: String,
        account_id: String,
    },
    IdentityUnlinkAccount {
        account_id: String,
    },
    SessionPut {
        token_digest: String,
        account_id: String,
        auth_epoch: u64,
        expires_at: i64,
    },
    SessionRevoke {
        token_digest: String,
    },
    DeletionTombstone {
        installation_digest: String,
        account_id: String,
        deleted_at: i64,
    },
    RevocationEffectQueued {
        effect_id: String,
        account_id: String,
        provider: String,
        sealed_token: String,
    },
}

/// One immutable logical log record representing one committed store position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalLogRecord {
    pub incarnation: u64,
    pub position: u64,
    pub is_erasure: bool,
    pub changes: Vec<LogicalChange>,
    pub record_sha256: String,
}

impl LogicalLogRecord {
    pub fn build(
        incarnation: u64,
        position: u64,
        is_erasure: bool,
        changes: Vec<LogicalChange>,
    ) -> Self {
        let payload = serde_json::to_vec(&(&incarnation, &position, &is_erasure, &changes)).unwrap();
        let record_sha256 = hex_encode(&sha256(&payload));
        Self {
            incarnation,
            position,
            is_erasure,
            changes,
            record_sha256,
        }
    }

    pub fn verify_digest(&self) -> bool {
        let payload =
            serde_json::to_vec(&(&self.incarnation, &self.position, &self.is_erasure, &self.changes))
                .unwrap();
        hex_encode(&sha256(&payload)) == self.record_sha256
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub incarnation: u64,
    pub base_position: u64,
    pub sha256: String,
}

/// Abstract off-machine archive sink supporting both local/mounted directories
/// ([`DirectoryArchive`]) and S3/R2-compatible object stores (`S3Archive`).
pub trait ArchiveSink: Send {
    fn contiguous_acked(&self) -> u64;
    fn highest_advertised_d(&self) -> u64;
    fn append_contiguous(&mut self, record: &LogicalLogRecord) -> Result<u64, String>;
    fn read_all_records(&self) -> Result<Vec<LogicalLogRecord>, String>;
    fn read_erasure_records(&self) -> Result<Vec<LogicalLogRecord>, String>;
}

/// Exclusive single-writer directory lock (`.serve.lock`) ensuring two server
/// processes cannot serve the same SQLite directory simultaneously (`LLP 5000 §10.1`).
pub struct ServeLock {
    path: PathBuf,
}

impl ServeLock {
    pub fn acquire(data_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        let path = data_dir.join(".serve.lock");
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(|e| {
                format!(
                    "failed to acquire exclusive lock {} (another snapback6 server may be running): {e}",
                    path.display()
                )
            })?;
        let _ = writeln!(f, "pid={}", std::process::id());
        let _ = f.sync_all();
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ServeLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Off-machine archive sink storing the contiguous logical log prefix and
/// a filtered erasure log (defense-in-depth for disaster restores).
pub struct DirectoryArchive {
    dir: PathBuf,
    contiguous_acked: u64,
    highest_advertised_d: u64,
}

impl DirectoryArchive {
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, String> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut archive = Self {
            dir,
            contiguous_acked: 0,
            highest_advertised_d: 0,
        };
        let records = archive.read_all_records()?;
        if let Some(last) = records.last() {
            archive.contiguous_acked = last.position;
        }
        if let Ok(text) = fs::read_to_string(archive.dir.join("advertised_d.txt"))
            && let Ok(v) = text.trim().parse::<u64>()
        {
            archive.highest_advertised_d = v;
        }
        Ok(archive)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn contiguous_acked(&self) -> u64 {
        self.contiguous_acked
    }

    pub fn highest_advertised_d(&self) -> u64 {
        self.highest_advertised_d
    }

    /// Append one logical position record contiguously off-machine and fsync.
    pub fn append_contiguous(&mut self, record: &LogicalLogRecord) -> Result<u64, String> {
        if record.position != self.contiguous_acked + 1 && self.contiguous_acked != 0 {
            return Err(format!(
                "non-contiguous archive append: expected {}, got {}",
                self.contiguous_acked + 1,
                record.position
            ));
        }
        let line = serde_json::to_string(record).map_err(|e| e.to_string())?;
        let log_path = self.dir.join("logical.jsonl");
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| e.to_string())?;
        writeln!(f, "{line}").map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;

        if record.is_erasure {
            let erasure_path = self.dir.join("erasure.jsonl");
            let mut ef = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&erasure_path)
                .map_err(|e| e.to_string())?;
            writeln!(ef, "{line}").map_err(|e| e.to_string())?;
            ef.sync_all().map_err(|e| e.to_string())?;
        }

        self.contiguous_acked = record.position;
        if self.contiguous_acked > self.highest_advertised_d {
            self.highest_advertised_d = self.contiguous_acked;
            let mut df = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(self.dir.join("advertised_d.txt"))
                .map_err(|e| e.to_string())?;
            write!(df, "{}", self.highest_advertised_d).map_err(|e| e.to_string())?;
            df.sync_all().map_err(|e| e.to_string())?;
        }
        Ok(self.contiguous_acked)
    }

    pub fn read_all_records(&self) -> Result<Vec<LogicalLogRecord>, String> {
        read_jsonl(&self.dir.join("logical.jsonl"))
    }

    pub fn read_erasure_records(&self) -> Result<Vec<LogicalLogRecord>, String> {
        read_jsonl(&self.dir.join("erasure.jsonl"))
    }
}

impl ArchiveSink for DirectoryArchive {
    fn contiguous_acked(&self) -> u64 {
        self.contiguous_acked()
    }
    fn highest_advertised_d(&self) -> u64 {
        self.highest_advertised_d()
    }
    fn append_contiguous(&mut self, record: &LogicalLogRecord) -> Result<u64, String> {
        DirectoryArchive::append_contiguous(self, record)
    }
    fn read_all_records(&self) -> Result<Vec<LogicalLogRecord>, String> {
        DirectoryArchive::read_all_records(self)
    }
    fn read_erasure_records(&self) -> Result<Vec<LogicalLogRecord>, String> {
        DirectoryArchive::read_erasure_records(self)
    }
}

fn read_jsonl(path: &Path) -> Result<Vec<LogicalLogRecord>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let rec: LogicalLogRecord = serde_json::from_str(line).map_err(|e| e.to_string())?;
        if !rec.verify_digest() {
            return Err(format!("corrupt archive record at position {}", rec.position));
        }
        out.push(rec);
    }
    Ok(out)
}

/// Convenience wrapper opening a SQLite file and running [`backup_online`].
pub fn backup_sqlite_file(db_path: &Path, dest_path: &Path) -> Result<BackupManifest, String> {
    let conn = Connection::open(db_path)
        .map_err(|e| format!("open {}: {e}", db_path.display()))?;
    backup_online(&conn, dest_path)
}

/// Take a live, non-blocking SQLite snapshot via `VACUUM INTO` while the server
/// continues serving, verify `PRAGMA integrity_check`, and return a signed manifest.
pub fn backup_online(
    conn: &Connection,
    dest_path: &Path,
) -> Result<BackupManifest, String> {
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if dest_path.exists() {
        fs::remove_file(dest_path).map_err(|e| e.to_string())?;
    }
    let escaped = dest_path
        .to_string_lossy()
        .replace('\'', "''");
    conn.execute_batch(&format!("VACUUM INTO '{escaped}';"))
        .map_err(|e| format!("VACUUM INTO failed: {e}"))?;

    // Verify integrity and read the exact consistent snapshot metadata captured inside it.
    let check_conn = Connection::open(dest_path).map_err(|e| e.to_string())?;
    let integrity: String = check_conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if integrity != "ok" {
        return Err(format!("backup integrity check failed: {integrity}"));
    }
    let (incarnation, base_position): (i64, i64) = check_conn
        .query_row(
            "SELECT incarnation, position FROM sb6_meta WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    drop(check_conn);

    let file_bytes = fs::read(dest_path).map_err(|e| e.to_string())?;
    let manifest = BackupManifest {
        incarnation: incarnation as u64,
        base_position: base_position as u64,
        sha256: hex_encode(&sha256(&file_bytes)),
    };
    let manifest_path = dest_path.with_extension("manifest.json");
    fs::write(
        manifest_path,
        serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(manifest)
}

/// Apply one logical write-set record directly into a restored SQLite transaction
/// (zero re-execution of historical door rules!).
pub fn apply_logical_record(tx: &rusqlite::Transaction<'_>, rec: &LogicalLogRecord) -> Result<(), String> {
    for change in &rec.changes {
        match change {
            LogicalChange::RowPut {
                partition,
                collection,
                key,
                value,
                position,
            } => {
                tx.execute(
                    "INSERT INTO sb6_rows (partition_key, collection, row_key, value, updated_pos)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(partition_key, collection, row_key)
                     DO UPDATE SET value = excluded.value, updated_pos = excluded.updated_pos",
                    params![partition, collection, key, value, *position as i64],
                )
                .map_err(|e| e.to_string())?;
            }
            LogicalChange::RowDelete {
                partition,
                collection,
                key,
                position,
            } => {
                tx.execute(
                    "DELETE FROM sb6_rows WHERE partition_key = ?1 AND collection = ?2 AND row_key = ?3",
                    params![partition, collection, key],
                )
                .map_err(|e| e.to_string())?;
                tx.execute(
                    "INSERT INTO sb6_gone (partition_key, collection, row_key, gone_pos)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(partition_key, collection, row_key)
                     DO UPDATE SET gone_pos = excluded.gone_pos",
                    params![partition, collection, key, *position as i64],
                )
                .map_err(|e| e.to_string())?;
            }
            LogicalChange::AccountState {
                account_id,
                kind,
                status,
                auth_epoch,
                deleted_at,
            } => {
                tx.execute(
                    "INSERT INTO sb6_accounts (account_id, kind, status, auth_epoch, deleted_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(account_id)
                     DO UPDATE SET kind = excluded.kind, status = excluded.status,
                                   auth_epoch = excluded.auth_epoch, deleted_at = excluded.deleted_at",
                    params![account_id, kind, status, *auth_epoch as i64, deleted_at],
                )
                .map_err(|e| e.to_string())?;
            }
            LogicalChange::IdentityLink {
                provider,
                subject,
                account_id,
            } => {
                tx.execute(
                    "INSERT INTO sb6_identities (provider, subject, account_id)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(provider, subject) DO UPDATE SET account_id = excluded.account_id",
                    params![provider, subject, account_id],
                )
                .map_err(|e| e.to_string())?;
            }
            LogicalChange::IdentityUnlinkAccount { account_id } => {
                tx.execute(
                    "DELETE FROM sb6_identities WHERE account_id = ?1",
                    params![account_id],
                )
                .map_err(|e| e.to_string())?;
            }
            LogicalChange::SessionPut {
                token_digest,
                account_id,
                auth_epoch,
                expires_at,
            } => {
                tx.execute(
                    "INSERT INTO sb6_sessions (token_digest, account_id, auth_epoch, expires_at, revoked)
                     VALUES (?1, ?2, ?3, ?4, 0)
                     ON CONFLICT(token_digest) DO UPDATE SET auth_epoch = excluded.auth_epoch, revoked = 0",
                    params![token_digest, account_id, *auth_epoch as i64, expires_at],
                )
                .map_err(|e| e.to_string())?;
            }
            LogicalChange::SessionRevoke { token_digest } => {
                tx.execute(
                    "UPDATE sb6_sessions SET revoked = 1 WHERE token_digest = ?1",
                    params![token_digest],
                )
                .map_err(|e| e.to_string())?;
            }
            LogicalChange::DeletionTombstone {
                installation_digest,
                account_id,
                deleted_at,
            } => {
                tx.execute(
                    "INSERT OR REPLACE INTO sb6_deletion_tombstones (installation_digest, account_id, deleted_at)
                     VALUES (?1, ?2, ?3)",
                    params![installation_digest, account_id, deleted_at],
                )
                .map_err(|e| e.to_string())?;
            }
            LogicalChange::RevocationEffectQueued {
                effect_id,
                account_id,
                provider,
                sealed_token,
            } => {
                tx.execute(
                    "INSERT OR IGNORE INTO sb6_revocation_effects (effect_id, account_id, provider, sealed_token, delivered)
                     VALUES (?1, ?2, ?3, ?4, 0)",
                    params![effect_id, account_id, provider, sealed_token],
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

/// Restore a database from a `VACUUM INTO` snapshot base + contiguous off-machine
/// logical log records + defense-in-depth erasure log replay.
///
/// - Refuses restoring below `archive.highest_advertised_d()` unless `accept_data_loss == true`.
/// - Always mints a strictly new, non-zero `incarnation` != prior incarnation!
// @ref LLP 5000.005#d1-unified-off-machine-archive--live-snapshots-compliance-barriers-and-p9p11-amendments-amending-llp-5000-102--llp-5000000 — safe restore minting new incarnation and replaying erasure log
pub fn restore_from_backup(
    backup_sqlite: &Path,
    archive: &DirectoryArchive,
    target_sqlite: &Path,
    accept_data_loss: bool,
) -> Result<(u64, u64), String> {
    restore_from_archive_sink(backup_sqlite, archive, target_sqlite, accept_data_loss)
}

/// Restore a database from a `VACUUM INTO` snapshot base + any [`ArchiveSink`]
/// (`DirectoryArchive` or `S3Archive`).
pub fn restore_from_archive_sink(
    backup_sqlite: &Path,
    archive: &dyn ArchiveSink,
    target_sqlite: &Path,
    accept_data_loss: bool,
) -> Result<(u64, u64), String> {
    if let Some(parent) = target_sqlite.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::copy(backup_sqlite, target_sqlite).map_err(|e| e.to_string())?;
    let mut conn = Connection::open(target_sqlite).map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;")
        .map_err(|e| e.to_string())?;

    let (old_incarnation, base_pos): (i64, i64) = conn
        .query_row(
            "SELECT incarnation, position FROM sb6_meta WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| e.to_string())?;
    let old_incarnation = old_incarnation as u64;
    let mut restored_pos = base_pos as u64;

    let all_records = archive.read_all_records()?;
    let replay_records: Vec<&LogicalLogRecord> = all_records
        .iter()
        .filter(|r| r.incarnation == old_incarnation && r.position > restored_pos)
        .collect();
    if let Some(last) = replay_records.last() {
        restored_pos = last.position;
    }

    if !accept_data_loss && restored_pos < archive.highest_advertised_d() {
        return Err(format!(
            "refusing restore at position {restored_pos} below advertised D={}; pass --accept-data-loss to override",
            archive.highest_advertised_d()
        ));
    }

    // Mint a strictly new, non-zero incarnation.
    let mut new_incarnation = old_incarnation;
    while new_incarnation == 0 || new_incarnation == old_incarnation {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        new_incarnation = u64::from_be_bytes(bytes);
    }

    let erasure_records = archive.read_erasure_records()?;

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    for rec in replay_records {
        apply_logical_record(&tx, rec)?;
    }
    // Always replay filtered erasure log as defense-in-depth (crucial for disaster restores!).
    for erec in &erasure_records {
        apply_logical_record(&tx, erec)?;
    }
    // Reset per-installation frontiers for the new incarnation so clients re-sync & replay cleanly.
    tx.execute("DELETE FROM sb6_installations", [])
        .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM sb6_verdicts", [])
        .map_err(|e| e.to_string())?;
    tx.execute(
        "UPDATE sb6_meta SET incarnation = ?1, position = ?2, durable_position = ?2 WHERE id = 1",
        params![new_incarnation as i64, restored_pos as i64],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;

    Ok((new_incarnation, restored_pos))
}
