//! Supervised transactional effects outbox (`sb6_effects`) and durable scheduler
//! (`sb6_schedules`) gated strictly on `effective_gate_pos` (`LLP 5000.007 D5`).
//!
//! - Every effect carries `(origin_incarnation, origin_pos, decision_pos, op_tag, payload_json,
//!   idempotency_key)` and is leased ONLY when `decision_pos <= effective_gate_pos` (`C` in
//!   `Ephemeral`, `D` in `AsyncArchive` / `SyncArchive`).
//! - Two-phase lease + post-delivery ack: sensitive payloads remain intact across worker
//!   crashes and are scrubbed strictly in `ack_effect` AFTER external delivery succeeds!
//!
//! `#![forbid(unsafe_code)]`.

// @ref LLP 5000.007#d5-closed-rule-engine-73--durable-d-gated-two-phase-supervised-worker-74 — transactional effect outbox gated on effective_gate_pos with two-phase lease and post-delivery ack
use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use snapback6_wire::{hex_encode, sha256};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableEffect {
    pub effect_id: String,
    pub origin_incarnation: u64,
    pub origin_pos: u64,
    pub decision_pos: u64,
    pub op_tag: String,
    pub payload_json: String,
    pub idempotency_key: String,
    pub attempts: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableSchedule {
    pub schedule_id: String,
    pub run_at_ms: i64,
    pub interval_ms: Option<i64>,
    pub action_json: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryResult {
    Ack,
    RetryAfterMs(i64),
    DeadLetter,
}

/// Pluggable external effect handler run by the supervised worker loop.
pub trait EffectDispatcher: Send + Sync {
    fn dispatch(&self, effect: &DurableEffect) -> DeliveryResult;
}

/// Deterministic idempotency key derived from `(origin_incarnation, origin_pos, op_tag)`
/// so retries across crashes or restores never double-charge or duplicate webhooks!
pub fn derive_idempotency_key(origin_incarnation: u64, origin_pos: u64, op_tag: &str) -> String {
    let raw = format!("sb6:effect:{origin_incarnation}:{origin_pos}:{op_tag}");
    hex_encode(&sha256(raw.as_bytes()))
}

/// SQLite-backed durable effects & schedules store (uses the server's writer connection).
pub struct WorkerStore {
    conn: Connection,
}

impl WorkerStore {
    pub fn open(sqlite_path: &std::path::Path) -> Result<Self, String> {
        if let Some(parent) = sqlite_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let conn = Connection::open(sqlite_path).map_err(|e| e.to_string())?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS sb6_effects (
                 effect_id TEXT PRIMARY KEY,
                 origin_incarnation INTEGER NOT NULL,
                 origin_pos INTEGER NOT NULL,
                 decision_pos INTEGER NOT NULL,
                 op_tag TEXT NOT NULL,
                 payload_json TEXT NOT NULL,
                 idempotency_key TEXT NOT NULL UNIQUE,
                 lease_until INTEGER NOT NULL DEFAULT 0,
                 attempts INTEGER NOT NULL DEFAULT 0,
                 delivered INTEGER NOT NULL DEFAULT 0,
                 dead_letter INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_sb6_effects_ready
                 ON sb6_effects (delivered, dead_letter, decision_pos, lease_until);
             CREATE TABLE IF NOT EXISTS sb6_schedules (
                 schedule_id TEXT PRIMARY KEY,
                 run_at_ms INTEGER NOT NULL,
                 interval_ms INTEGER,
                 action_json TEXT NOT NULL,
                 fired INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_sb6_schedules_due
                 ON sb6_schedules (fired, run_at_ms);",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self { conn })
    }

    /// Enqueue an idempotent effect tied to `(origin_incarnation, origin_pos, decision_pos)`.
    pub fn enqueue_effect(
        &mut self,
        origin_incarnation: u64,
        origin_pos: u64,
        decision_pos: u64,
        op_tag: &str,
        payload_json: &str,
    ) -> Result<String, String> {
        let idem = derive_idempotency_key(origin_incarnation, origin_pos, op_tag);
        let effect_id = format!("eff:{origin_incarnation}:{origin_pos}:{op_tag}");
        self.conn
            .execute(
                "INSERT OR IGNORE INTO sb6_effects
                 (effect_id, origin_incarnation, origin_pos, decision_pos, op_tag, payload_json, idempotency_key, lease_until, attempts, delivered, dead_letter)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, 0, 0)",
                params![
                    effect_id,
                    origin_incarnation as i64,
                    origin_pos as i64,
                    decision_pos as i64,
                    op_tag,
                    payload_json,
                    idem
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(effect_id)
    }

    /// Phase 1: lease ready effects strictly where `decision_pos <= effective_gate_pos` and
    /// `lease_until <= now_ms`. Leaves `payload_json` intact across crashes!
    pub fn lease_ready_effects(
        &mut self,
        effective_gate_pos: u64,
        now_ms: i64,
        lease_ms: i64,
        limit: usize,
    ) -> Result<Vec<DurableEffect>, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let rows: Vec<DurableEffect> = {
            let mut stmt = tx
                .prepare(
                    "SELECT effect_id, origin_incarnation, origin_pos, decision_pos, op_tag, payload_json, idempotency_key, attempts
                     FROM sb6_effects
                     WHERE delivered = 0 AND dead_letter = 0
                       AND decision_pos <= ?1 AND lease_until <= ?2
                     ORDER BY decision_pos ASC, effect_id ASC
                     LIMIT ?3",
                )
                .map_err(|e| e.to_string())?;
            let iter = stmt
                .query_map(
                    params![effective_gate_pos as i64, now_ms, limit.max(1) as i64],
                    |r| {
                        Ok(DurableEffect {
                            effect_id: r.get(0)?,
                            origin_incarnation: r.get::<_, i64>(1)? as u64,
                            origin_pos: r.get::<_, i64>(2)? as u64,
                            decision_pos: r.get::<_, i64>(3)? as u64,
                            op_tag: r.get(4)?,
                            payload_json: r.get(5)?,
                            idempotency_key: r.get(6)?,
                            attempts: (r.get::<_, i64>(7)? as u32) + 1,
                        })
                    },
                )
                .map_err(|e| e.to_string())?;
            iter.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        let next_lease = now_ms.saturating_add(lease_ms.max(1));
        for eff in &rows {
            tx.execute(
                "UPDATE sb6_effects SET lease_until = ?1, attempts = attempts + 1 WHERE effect_id = ?2",
                params![next_lease, eff.effect_id],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(rows)
    }

    /// Phase 2: mark `delivered = 1` AND scrub sensitive payload strictly AFTER delivery!
    pub fn ack_effect(&mut self, effect_id: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE sb6_effects SET delivered = 1, payload_json = '{}' WHERE effect_id = ?1",
                params![effect_id],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Re-schedule an effect after transient failure, or dead-letter once `max_attempts` is exceeded.
    pub fn nack_effect(
        &mut self,
        effect_id: &str,
        now_ms: i64,
        retry_after_ms: i64,
        max_attempts: u32,
    ) -> Result<bool, String> {
        let attempts: u32 = self
            .conn
            .query_row(
                "SELECT attempts FROM sb6_effects WHERE effect_id = ?1",
                params![effect_id],
                |r| Ok(r.get::<_, i64>(0)? as u32),
            )
            .map_err(|e| e.to_string())?;
        if attempts >= max_attempts {
            self.conn
                .execute(
                    "UPDATE sb6_effects SET dead_letter = 1 WHERE effect_id = ?1",
                    params![effect_id],
                )
                .map_err(|e| e.to_string())?;
            return Ok(true);
        }
        let next_try = now_ms.saturating_add(retry_after_ms.max(1));
        self.conn
            .execute(
                "UPDATE sb6_effects SET lease_until = ?1 WHERE effect_id = ?2",
                params![next_try, effect_id],
            )
            .map_err(|e| e.to_string())?;
        Ok(false)
    }

    /// Run one supervised poll pass against `dispatcher`.
    pub fn run_once(
        &mut self,
        effective_gate_pos: u64,
        now_ms: i64,
        lease_ms: i64,
        max_attempts: u32,
        dispatcher: &dyn EffectDispatcher,
    ) -> Result<usize, String> {
        let leased = self.lease_ready_effects(effective_gate_pos, now_ms, lease_ms, 32)?;
        let mut acked = 0usize;
        for eff in leased {
            match dispatcher.dispatch(&eff) {
                DeliveryResult::Ack => {
                    self.ack_effect(&eff.effect_id)?;
                    acked += 1;
                }
                DeliveryResult::RetryAfterMs(delay) => {
                    self.nack_effect(&eff.effect_id, now_ms, delay, max_attempts)?;
                }
                DeliveryResult::DeadLetter => {
                    self.nack_effect(&eff.effect_id, now_ms, 0, 0)?;
                }
            }
        }
        Ok(acked)
    }

    pub fn pending_effect_count(&self) -> Result<usize, String> {
        let cnt: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sb6_effects WHERE delivered = 0 AND dead_letter = 0",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(cnt as usize)
    }

    pub fn dead_letter_count(&self) -> Result<usize, String> {
        let cnt: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sb6_effects WHERE dead_letter = 1",
                [],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        Ok(cnt as usize)
    }

    pub fn upsert_schedule(&mut self, sched: &DurableSchedule) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO sb6_schedules (schedule_id, run_at_ms, interval_ms, action_json, fired)
                 VALUES (?1, ?2, ?3, ?4, 0)
                 ON CONFLICT(schedule_id) DO UPDATE SET
                   run_at_ms = excluded.run_at_ms,
                   interval_ms = excluded.interval_ms,
                   action_json = excluded.action_json,
                   fired = 0",
                params![
                    sched.schedule_id,
                    sched.run_at_ms,
                    sched.interval_ms,
                    sched.action_json
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Pop all due schedules (`run_at_ms <= now_ms`), advancing recurring schedules atomically.
    pub fn pop_due_schedules(&mut self, now_ms: i64) -> Result<Vec<DurableSchedule>, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let due: Vec<DurableSchedule> = {
            let mut stmt = tx
                .prepare(
                    "SELECT schedule_id, run_at_ms, interval_ms, action_json
                     FROM sb6_schedules WHERE fired = 0 AND run_at_ms <= ?1 ORDER BY run_at_ms ASC",
                )
                .map_err(|e| e.to_string())?;
            let iter = stmt
                .query_map(params![now_ms], |r| {
                    Ok(DurableSchedule {
                        schedule_id: r.get(0)?,
                        run_at_ms: r.get(1)?,
                        interval_ms: r.get(2)?,
                        action_json: r.get(3)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            iter.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        for s in &due {
            if let Some(iv) = s.interval_ms.filter(|&v| v > 0) {
                tx.execute(
                    "UPDATE sb6_schedules SET run_at_ms = ?1 WHERE schedule_id = ?2",
                    params![now_ms.saturating_add(iv), s.schedule_id],
                )
                .map_err(|e| e.to_string())?;
            } else {
                tx.execute(
                    "UPDATE sb6_schedules SET fired = 1 WHERE schedule_id = ?1",
                    params![s.schedule_id],
                )
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(due)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FailOnceDispatcher {
        calls: AtomicUsize,
    }

    impl EffectDispatcher for FailOnceDispatcher {
        fn dispatch(&self, _effect: &DurableEffect) -> DeliveryResult {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                DeliveryResult::RetryAfterMs(500)
            } else {
                DeliveryResult::Ack
            }
        }
    }

    #[test]
    fn effects_are_gated_on_effective_gate_pos_and_survive_crash_before_ack() {
        let mut store = WorkerStore::open_in_memory().unwrap();
        let eff_id = store
            .enqueue_effect(1, 5, 5, "apple_revoke", r#"{"secret":"tok-123"}"#)
            .unwrap();

        // Gate at 4 (< decision_pos 5): MUST NOT lease!
        assert!(store.lease_ready_effects(4, 1_000, 10_000, 10).unwrap().is_empty());

        // Gate advances to 5: lease #1 succeeds; simulate worker crash BEFORE ack!
        let leased1 = store.lease_ready_effects(5, 1_000, 5_000, 10).unwrap();
        assert_eq!(leased1.len(), 1);
        assert_eq!(leased1[0].effect_id, eff_id);
        assert!(leased1[0].payload_json.contains("tok-123"));
        let idem1 = leased1[0].idempotency_key.clone();

        // While lease active (now=2_000 < 6_000): another worker MUST NOT double-lease!
        assert!(store.lease_ready_effects(5, 2_000, 5_000, 10).unwrap().is_empty());

        // Lease expires after simulated crash (now=6_001): re-leased with IDENTICAL payload & idempotency_key!
        let leased2 = store.lease_ready_effects(5, 6_001, 5_000, 10).unwrap();
        assert_eq!(leased2.len(), 1);
        assert_eq!(leased2[0].idempotency_key, idem1);
        assert!(leased2[0].payload_json.contains("tok-123"));
        assert_eq!(leased2[0].attempts, 2);

        // Ack scrubs payload and marks delivered!
        store.ack_effect(&eff_id).unwrap();
        assert_eq!(store.pending_effect_count().unwrap(), 0);
        let scrubbed: String = store
            .conn
            .query_row(
                "SELECT payload_json FROM sb6_effects WHERE effect_id = ?1",
                params![eff_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(scrubbed, "{}");
    }

    #[test]
    fn dispatcher_retry_backoff_and_durable_schedules_work() {
        let mut store = WorkerStore::open_in_memory().unwrap();
        store
            .enqueue_effect(2, 10, 10, "webhook", r#"{"event":"paid"}"#)
            .unwrap();
        let disp = FailOnceDispatcher {
            calls: AtomicUsize::new(0),
        };
        assert_eq!(store.run_once(10, 1_000, 5_000, 3, &disp).unwrap(), 0);
        assert_eq!(store.pending_effect_count().unwrap(), 1);
        assert_eq!(store.run_once(10, 1_600, 5_000, 3, &disp).unwrap(), 1);
        assert_eq!(store.pending_effect_count().unwrap(), 0);

        // Recurring + one-shot schedules
        store
            .upsert_schedule(&DurableSchedule {
                schedule_id: "daily_cleanup".into(),
                run_at_ms: 2_000,
                interval_ms: Some(1_000),
                action_json: r#"{"op":"sweep"}"#.into(),
            })
            .unwrap();
        store
            .upsert_schedule(&DurableSchedule {
                schedule_id: "once".into(),
                run_at_ms: 2_000,
                interval_ms: None,
                action_json: r#"{"op":"remind"}"#.into(),
            })
            .unwrap();
        let due1 = store.pop_due_schedules(2_000).unwrap();
        assert_eq!(due1.len(), 2);
        assert!(store.pop_due_schedules(2_500).unwrap().is_empty());
        let due2 = store.pop_due_schedules(3_000).unwrap();
        assert_eq!(due2.len(), 1);
        assert_eq!(due2[0].schedule_id, "daily_cleanup");
    }
}
