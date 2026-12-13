pub mod memory;
pub mod schedule;

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use lattice_core::domain::{
    ArtifactRef, BUILTIN_HARNESS_PROFILES, BundleGraphCycleGuard, BundleGraphEdge,
    BundleGraphNode, BundleGraphSnapshot, BundleSummary, DurableMessage, HarnessProfile,
    InferenceEndpoint, ResolvedHarnessConfig, SUPPORTED_HARNESS_PROVIDERS, SUPPORTED_WIRE_APIS,
    default_builtin_harness_profiles, resolve_harness_profile,
};
use lattice_core::{STORAGE_SCHEMA_VERSION, sha256_hex};
pub use memory::{MEMORY_CATEGORIES, MEMORY_SCOPES, MemoryInput, MemoryRecord, MemoryStore};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
pub use schedule::{CronSchedule, CronScheduleInput, ParsedCron};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

pub const SQLITE_V1_DDL: &str =
    include_str!("../../../documentation/reference/schemas/storage.v1.sqlite.sql");

pub const SQLITE_V2_MIGRATION_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS semantic_memories (
    memory_id        TEXT PRIMARY KEY,
    scope            TEXT NOT NULL CHECK (scope IN ('global','bundle','repo')),
    scope_key        TEXT NOT NULL DEFAULT '',
    category         TEXT NOT NULL CHECK (category IN ('episodic','semantic','procedural')),
    title            TEXT NOT NULL,
    content          TEXT NOT NULL,
    tags_json        TEXT NOT NULL DEFAULT '[]',
    importance       INTEGER NOT NULL DEFAULT 3 CHECK (importance BETWEEN 1 AND 5),
    pinned           INTEGER NOT NULL DEFAULT 0,
    source_run_id    TEXT,
    source_bundle_id TEXT,
    embedding_json   TEXT,
    access_count     INTEGER NOT NULL DEFAULT 0,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL,
    expires_at       TEXT
);

CREATE INDEX IF NOT EXISTS idx_memories_scope ON semantic_memories (scope, scope_key, pinned DESC, importance DESC);
CREATE INDEX IF NOT EXISTS idx_memories_expires ON semantic_memories (expires_at);

CREATE VIRTUAL TABLE IF NOT EXISTS semantic_memories_fts USING fts5(
    title,
    content,
    tags_json,
    content='semantic_memories',
    content_rowid='rowid',
    tokenize='porter unicode61'
);

CREATE TRIGGER IF NOT EXISTS trg_semantic_memories_ai AFTER INSERT ON semantic_memories BEGIN
    INSERT INTO semantic_memories_fts(rowid, title, content, tags_json)
    VALUES (new.rowid, new.title, new.content, new.tags_json);
END;

CREATE TRIGGER IF NOT EXISTS trg_semantic_memories_ad AFTER DELETE ON semantic_memories BEGIN
    INSERT INTO semantic_memories_fts(semantic_memories_fts, rowid, title, content, tags_json)
    VALUES ('delete', old.rowid, old.title, old.content, old.tags_json);
END;

CREATE TRIGGER IF NOT EXISTS trg_semantic_memories_au AFTER UPDATE ON semantic_memories BEGIN
    INSERT INTO semantic_memories_fts(semantic_memories_fts, rowid, title, content, tags_json)
    VALUES ('delete', old.rowid, old.title, old.content, old.tags_json);
    INSERT INTO semantic_memories_fts(rowid, title, content, tags_json)
    VALUES (new.rowid, new.title, new.content, new.tags_json);
END;

CREATE TABLE IF NOT EXISTS cron_schedules (
    schedule_id      TEXT PRIMARY KEY,
    name             TEXT NOT NULL,
    bundle_id        TEXT NOT NULL,
    bundle_version   TEXT,
    cron_expr        TEXT NOT NULL,
    enabled          INTEGER NOT NULL DEFAULT 0,
    inputs_json      TEXT NOT NULL DEFAULT '{}',
    harness_override TEXT,
    last_run_at      TEXT,
    last_run_id      TEXT,
    next_run_at      TEXT,
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_cron_schedules_due ON cron_schedules (enabled, next_run_at);
"#;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("version immutable: bundle '{0}' version '{1}' already exists")]
    VersionImmutable(String, String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("invalid artifact name: {0}")]
    InvalidArtifactName(String),
}

pub struct Storage {
    conn: Connection,
    data_dir: PathBuf,
}

impl Storage {
    /// Opens `<data_dir>/state/lattice.db` with WAL + `synchronous=FULL` + `foreign_keys=ON`,
    /// taking an automatic `VACUUM INTO` pre-migration backup when upgrading (ADR-0014).
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let state_dir = data_dir.join("state");
        let backup_dir = state_dir.join("backups");
        let runs_dir = data_dir.join("runs");
        fs::create_dir_all(&state_dir)?;
        fs::create_dir_all(&runs_dir)?;
        fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700))?;

        let db_path = state_dir.join("lattice.db");
        let existed = db_path.exists();
        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;

        let has_ledger: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_migrations'",
            [],
            |r| r.get(0),
        )?;
        let current_ver: i64 = if has_ledger == 0 {
            0
        } else {
            conn.query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                [],
                |r| r.get(0),
            )?
        };

        if current_ver < STORAGE_SCHEMA_VERSION {
            if existed && current_ver > 0 {
                fs::create_dir_all(&backup_dir)?;
                let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
                let backup_file = backup_dir.join(format!("lattice-v{current_ver}-{ts}.db"));
                conn.execute(&format!("VACUUM INTO '{}'", backup_file.display()), [])?;
                fs::set_permissions(&backup_file, fs::Permissions::from_mode(0o600))?;
            }
            if current_ver < 1 {
                conn.execute_batch(SQLITE_V1_DDL)?;
                conn.execute(
                    "INSERT OR IGNORE INTO schema_migrations (version, name, checksum_sha256, applied_at)
                     VALUES (1, '0001_initial', ?1, ?2)",
                    params![sha256_hex(SQLITE_V1_DDL.as_bytes()), now_rfc3339()],
                )?;
            }
            if current_ver < 2 {
                conn.execute_batch(SQLITE_V2_MIGRATION_DDL)?;
                conn.execute(
                    "INSERT OR IGNORE INTO schema_migrations (version, name, checksum_sha256, applied_at)
                     VALUES (2, '0002_memory_and_schedules', ?1, ?2)",
                    params![
                        sha256_hex(SQLITE_V2_MIGRATION_DDL.as_bytes()),
                        now_rfc3339()
                    ],
                )?;
            }
        }

        if db_path.exists() {
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(Self { conn, data_dir })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn backup_to(&self, dest: &Path) -> Result<(), StorageError> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if dest.exists() {
            fs::remove_file(dest)?;
        }
        self.conn
            .execute(&format!("VACUUM INTO '{}'", dest.display()), [])?;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    pub fn register_bundle(
        &mut self,
        source_yaml: &str,
        canonical_doc: &Value,
    ) -> Result<BundleSummary, StorageError> {
        let bundle_id = canonical_doc["metadata"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let version = canonical_doc["metadata"]["version"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let name = canonical_doc["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let description = canonical_doc["metadata"]["description"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let invocation_criteria = canonical_doc["discovery"]["invocation_criteria"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let tags: Vec<String> = canonical_doc["metadata"]
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| t.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let canonical_json = serde_json::to_string(canonical_doc)?;
        let digest = sha256_hex(canonical_json.as_bytes());
        let tags_json = serde_json::to_string(&tags)?;
        let ts = now_rfc3339();

        let res = self.conn.execute(
            "INSERT INTO agent_bundles
             (bundle_id, version, name, description, invocation_criteria, tags_json, source_yaml, canonical_json, content_sha256, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                bundle_id,
                version,
                name,
                description,
                invocation_criteria,
                tags_json,
                source_yaml,
                canonical_json,
                digest,
                ts
            ],
        );
        if let Err(rusqlite::Error::SqliteFailure(err, _)) = &res
            && err.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
        {
            return Err(StorageError::VersionImmutable(bundle_id, version));
        }
        res?;

        Ok(BundleSummary {
            bundle_id,
            version,
            name,
            description,
            invocation_criteria,
            tags,
        })
    }

    pub fn list_bundles(&self) -> Result<Vec<BundleSummary>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT bundle_id, version, name, description, invocation_criteria, tags_json
             FROM agent_bundles ORDER BY bundle_id, created_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            let tags_raw: String = r.get(5)?;
            let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
            Ok(BundleSummary {
                bundle_id: r.get(0)?,
                version: r.get(1)?,
                name: r.get(2)?,
                description: r.get(3)?,
                invocation_criteria: r.get(4)?,
                tags,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_bundle(
        &self,
        bundle_id: &str,
        version: Option<&str>,
    ) -> Result<(String, Value), StorageError> {
        let row: Option<(String, String)> = if let Some(ver) = version {
            self.conn
                .query_row(
                    "SELECT version, canonical_json FROM agent_bundles WHERE bundle_id = ?1 AND version = ?2",
                    params![bundle_id, ver],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
        } else {
            self.conn
                .query_row(
                    "SELECT version, canonical_json FROM agent_bundles WHERE bundle_id = ?1 ORDER BY created_at DESC LIMIT 1",
                    params![bundle_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
        };
        match row {
            Some((ver, raw)) => Ok((ver, serde_json::from_str(&raw)?)),
            None => Err(StorageError::NotFound(format!(
                "bundle '{bundle_id}' (version {:?})",
                version
            ))),
        }
    }

    /// Atomically creates a pinned Bundle Run, populates step_executions & step_cycle_counters,
    /// writes checkpoint seq=1, and queues the initial delegation message in the durable outbox.
    pub fn start_bundle_run(
        &mut self,
        bundle_id: &str,
        version: Option<&str>,
        inputs: &Value,
        parent_run_id: Option<&str>,
        parent_step_id: Option<&str>,
    ) -> Result<(String, String), StorageError> {
        let (pinned_ver, doc) = self.get_bundle(bundle_id, version)?;
        let run_id = format!("run_{}", Uuid::now_v7().simple());
        let ts = now_rfc3339();
        let entry_step = doc["graph"]["entry"].as_str().unwrap_or_default().to_string();
        let steps = doc["graph"]["steps"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let inputs_json = serde_json::to_string(inputs)?;

        let coord_harness = doc["escalation_policy"]["coordinator"]["harness"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| {
                self.load_settings()
                    .ok()
                    .and_then(|s| s["orchestrator_harness"].as_str().map(String::from))
                    .unwrap_or_else(|| "codex".to_string())
            });
        let coord_seat_id = format!("{run_id}:coordinator");
        let repo_cwd = inputs.get("repo").and_then(|v| v.as_str());

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO bundle_runs
             (run_id, bundle_id, bundle_version, parent_run_id, parent_step_id, status, inputs_json, created_at, started_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,'queued',?6,?7,NULL,?7)",
            params![run_id, bundle_id, pinned_ver, parent_run_id, parent_step_id, inputs_json, ts],
        )?;
        // Dedicated per-run Bundle Coordinator Seat (mediation layer — watches bundle execution instead of the Orchestrator)
        tx.execute(
            "INSERT OR IGNORE INTO seats (seat_id, run_id, role, current_harness, worktree_path, status, created_at, updated_at)
             VALUES (?1,?2,'coordinator',?3,?4,'running',?5,?5)",
            params![coord_seat_id, run_id, coord_harness, repo_cwd, ts],
        )?;

        for (step_id, step) in &steps {
            let kind = step["kind"].as_str().unwrap_or("agent");
            let status = if step_id == &entry_step {
                "queued"
            } else {
                "pending"
            };
            let seat_id = if kind == "agent" {
                let seat_key = step
                    .get("seat")
                    .and_then(|v| v.as_str())
                    .unwrap_or(step_id.as_str());
                let sid = format!("{run_id}:{seat_key}");
                let role = step["role"].as_str().unwrap_or("default");
                tx.execute(
                    "INSERT OR IGNORE INTO seats (seat_id, run_id, role, status, created_at, updated_at)
                     VALUES (?1,?2,?3,'idle',?4,?4)",
                    params![sid, run_id, role, ts],
                )?;
                Some(sid)
            } else {
                None
            };

            tx.execute(
                "INSERT INTO step_executions
                 (run_id, step_id, branch_id, kind, status, seat_id, attempt_count, updated_at)
                 VALUES (?1,?2,'',?3,?4,?5,0,?6)",
                params![run_id, step_id, kind, status, seat_id, ts],
            )?;

            if kind == "parallel"
                && let Some(branches) = step["branches"].as_object()
            {
                for (branch_id, br) in branches {
                    let bkind = br["kind"].as_str().unwrap_or("agent");
                    let bseat = if bkind == "agent" {
                        let sk = br
                            .get("seat")
                            .and_then(|v| v.as_str())
                            .unwrap_or(branch_id.as_str());
                        let sid = format!("{run_id}:{sk}");
                        let role = br["role"].as_str().unwrap_or("default");
                        tx.execute(
                            "INSERT OR IGNORE INTO seats (seat_id, run_id, role, status, created_at, updated_at)
                             VALUES (?1,?2,?3,'idle',?4,?4)",
                            params![sid, run_id, role, ts],
                        )?;
                        Some(sid)
                    } else {
                        None
                    };
                    tx.execute(
                        "INSERT INTO step_executions
                         (run_id, step_id, branch_id, kind, status, seat_id, attempt_count, updated_at)
                         VALUES (?1,?2,?3,?4,'pending',?5,0,?6)",
                        params![run_id, step_id, branch_id, bkind, bseat, ts],
                    )?;
                }
            }

            if let Some(trans) = step["transitions"].as_object() {
                for (trigger, edge) in trans {
                    if let Some(obj) = edge.as_object()
                        && let (Some(target), Some(max_it), Some(on_ex)) = (
                            obj.get("target").and_then(|v| v.as_str()),
                            obj.get("max_iterations").and_then(|v| v.as_i64()),
                            obj.get("on_exhausted").and_then(|v| v.as_str()),
                        )
                    {
                        tx.execute(
                            "INSERT INTO step_cycle_counters
                             (run_id, source_step_id, trigger, target_step_id, iterations, max_iterations, on_exhausted, updated_at)
                             VALUES (?1,?2,?3,?4,0,?5,?6,?7)",
                            params![run_id, step_id, trigger, target, max_it, on_ex, ts],
                        )?;
                    }
                }
            }
        }

        // Atomic checkpoint seq=1 + initial outbox delegation message
        let chk_id = format!("chk_{}", Uuid::now_v7().simple());
        let state_json = json!({ "entry_step": entry_step, "pinned_version": pinned_ver }).to_string();
        tx.execute(
            "INSERT INTO checkpoints (checkpoint_id, run_id, seq, current_step_id, run_status, state_json, created_at)
             VALUES (?1,?2,1,?3,'queued',?4,?5)",
            params![chk_id, run_id, entry_step, state_json, ts],
        )?;

        let entry_dest = steps
            .get(&entry_step)
            .and_then(|s| s.get("seat").and_then(|v| v.as_str()).or(Some(entry_step.as_str())))
            .map(|sk| format!("{run_id}:{sk}"))
            .unwrap_or_else(|| "$runtime".to_string());
        let msg_id = format!("msg_{}", Uuid::now_v7().simple());
        let corr_id = format!("corr_{}", Uuid::now_v7().simple());
        let parts_json = json!([{
            "kind": "data",
            "schema": "lattice.delegation.v1",
            "data": { "step_id": entry_step, "inputs": inputs }
        }])
        .to_string();
        tx.execute(
            "INSERT INTO durable_messages
             (message_id, run_id, correlation_id, source_seat_id, destination_seat_id, type, delivery_status, parts_json, artifacts_json, created_at)
             VALUES (?1,?2,?3,'$runtime',?4,'delegation','queued',?5,'[]',?6)",
            params![msg_id, run_id, corr_id, entry_dest, parts_json, ts],
        )?;
        tx.commit()?;

        Ok((run_id, pinned_ver))
    }

    pub fn get_run_summary(&self, run_id: &str) -> Result<Value, StorageError> {
        let row: Option<(String, String, String, Option<String>, String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT bundle_id, bundle_version, status, parent_run_id, inputs_json, outputs_json
                 FROM bundle_runs WHERE run_id = ?1",
                params![run_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?;
        match row {
            Some((bundle_id, bundle_version, status, parent_run_id, inputs_raw, outputs_raw)) => {
                Ok(json!({
                    "run_id": run_id,
                    "bundle_id": bundle_id,
                    "bundle_version": bundle_version,
                    "status": status,
                    "parent_run_id": parent_run_id,
                    "inputs": serde_json::from_str::<Value>(&inputs_raw).unwrap_or(json!({})),
                    "outputs": outputs_raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                }))
            }
            None => Err(StorageError::NotFound(format!("run '{run_id}'"))),
        }
    }

    /// Returns live Bundle Graph snapshot for `bundle.graph.get` (`AT-10`).
    pub fn get_bundle_graph(&self, run_id: &str) -> Result<BundleGraphSnapshot, StorageError> {
        let header: Option<(String, String, String)> = self
            .conn
            .query_row(
                "SELECT bundle_id, bundle_version, status FROM bundle_runs WHERE run_id = ?1",
                params![run_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (bundle_id, bundle_version, run_status) =
            header.ok_or_else(|| StorageError::NotFound(format!("run '{run_id}'")))?;

        let mut stmt = self.conn.prepare(
            "SELECT step_id, branch_id, kind, status, seat_id, child_run_id, attempt_count
             FROM step_executions WHERE run_id = ?1 ORDER BY step_id, branch_id",
        )?;
        let nodes = stmt
            .query_map(params![run_id], |r| {
                Ok(BundleGraphNode {
                    step_id: r.get(0)?,
                    branch_id: r.get(1)?,
                    kind: r.get(2)?,
                    status: r.get(3)?,
                    seat_id: r.get(4)?,
                    child_run_id: r.get(5)?,
                    attempt_count: r.get(6)?,
                    live_activity: None,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut cstmt = self.conn.prepare(
            "SELECT source_step_id, trigger, target_step_id, iterations, max_iterations, on_exhausted
             FROM step_cycle_counters WHERE run_id = ?1 ORDER BY source_step_id, trigger",
        )?;
        let cycle_guards = cstmt
            .query_map(params![run_id], |r| {
                Ok(BundleGraphCycleGuard {
                    source_step_id: r.get(0)?,
                    trigger: r.get(1)?,
                    target_step_id: r.get(2)?,
                    iterations: r.get(3)?,
                    max_iterations: r.get(4)?,
                    on_exhausted: r.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut entry_step_id = String::new();
        let mut edges = Vec::new();
        if let Ok((_, doc)) = self.get_bundle(&bundle_id, Some(&bundle_version)) {
            entry_step_id = doc["graph"]["entry"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if let Some(steps) = doc["graph"]["steps"].as_object() {
                for (sid, sdef) in steps {
                    if let Some(trans) = sdef.get("transitions").and_then(|v| v.as_object()) {
                        for (trig, edge) in trans {
                            if let Some(tgt) = edge.as_str() {
                                edges.push(BundleGraphEdge {
                                    from_step_id: sid.clone(),
                                    trigger: trig.clone(),
                                    to_step_id: tgt.to_string(),
                                    is_cycle: false,
                                });
                            } else if let Some(obj) = edge.as_object()
                                && let Some(tgt) = obj.get("target").and_then(|v| v.as_str())
                            {
                                edges.push(BundleGraphEdge {
                                    from_step_id: sid.clone(),
                                    trigger: trig.clone(),
                                    to_step_id: tgt.to_string(),
                                    is_cycle: true,
                                });
                            }
                        }
                    }
                }
            }
        }

        Ok(BundleGraphSnapshot {
            run_id: run_id.to_string(),
            bundle_id,
            bundle_version,
            run_status,
            entry_step_id,
            nodes,
            edges,
            cycle_guards,
        })
    }

    /// Cancels a Bundle Run and cascades cancellation to all active child Bundle Runs (`ADR-0012`).
    pub fn cancel_bundle_run(&mut self, run_id: &str) -> Result<Vec<String>, StorageError> {
        let ts = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut to_cancel = vec![run_id.to_string()];
        let mut cancelled = Vec::new();

        while let Some(cur) = to_cancel.pop() {
            let exists: i64 = tx.query_row(
                "SELECT COUNT(*) FROM bundle_runs WHERE run_id = ?1",
                params![cur],
                |r| r.get(0),
            )?;
            if exists == 0 {
                if cur == run_id {
                    return Err(StorageError::NotFound(format!("run '{run_id}'")));
                }
                continue;
            }
            let mut cstmt = tx.prepare(
                "SELECT run_id FROM bundle_runs WHERE parent_run_id = ?1 AND status IN ('queued','running','waiting')",
            )?;
            let children: Vec<String> = cstmt
                .query_map(params![cur], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(cstmt);
            to_cancel.extend(children);

            tx.execute(
                "UPDATE bundle_runs SET status = 'cancelled', ended_at = ?2, updated_at = ?2
                 WHERE run_id = ?1 AND status IN ('queued','running','waiting')",
                params![cur, ts],
            )?;
            tx.execute(
                "UPDATE step_executions SET status = 'cancelled', ended_at = ?2, updated_at = ?2
                 WHERE run_id = ?1 AND status IN ('pending','queued','running','waiting')",
                params![cur, ts],
            )?;
            tx.execute(
                "UPDATE approvals_and_escalations SET status = 'cancelled', resolved_at = ?2
                 WHERE run_id = ?1 AND status = 'pending'",
                params![cur, ts],
            )?;
            cancelled.push(cur);
        }
        tx.commit()?;
        Ok(cancelled)
    }

    /// Permanently deletes a Bundle Run and all nested child runs + dependent SQLite records
    /// (seats, instances, steps, transcripts/FTS5, messages, checkpoints, artifacts, escalations, traces).
    /// Returns `(deleted_run_ids, seat_ids)`.
    pub fn delete_bundle_run(
        &mut self,
        run_id: &str,
    ) -> Result<(Vec<String>, Vec<String>), StorageError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM bundle_runs WHERE run_id = ?1",
            params![run_id],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Err(StorageError::NotFound(format!("run '{run_id}'")));
        }

        // Collect target run + all descendant child runs in BFS order, then delete in reverse (children first)
        let mut ordered = Vec::new();
        let mut queue = std::collections::VecDeque::from([run_id.to_string()]);
        while let Some(cur) = queue.pop_front() {
            ordered.push(cur.clone());
            let mut cstmt =
                tx.prepare("SELECT run_id FROM bundle_runs WHERE parent_run_id = ?1")?;
            let children: Vec<String> = cstmt
                .query_map(params![cur], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(cstmt);
            for ch in children {
                if !ordered.contains(&ch) {
                    queue.push_back(ch);
                }
            }
        }
        ordered.reverse();

        let mut all_seats = Vec::new();
        // Pass 1: delete all dependent rows across the entire run subtree FIRST so
        // cross-run FKs (like parent `step_executions.child_run_id -> child bundle_runs.run_id`)
        // never block child deletion under `PRAGMA foreign_keys = ON`.
        for rid in &ordered {
            let mut sstmt = tx.prepare("SELECT seat_id FROM seats WHERE run_id = ?1")?;
            let seats: Vec<String> = sstmt
                .query_map(params![rid], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(sstmt);
            all_seats.extend(seats);

            tx.execute(
                "UPDATE step_executions SET child_run_id = NULL WHERE child_run_id = ?1",
                params![rid],
            )?;
            tx.execute("DELETE FROM local_traces WHERE run_id = ?1", params![rid])?;
            tx.execute(
                "DELETE FROM approvals_and_escalations WHERE run_id = ?1",
                params![rid],
            )?;
            tx.execute("DELETE FROM artifacts WHERE run_id = ?1", params![rid])?;
            tx.execute(
                "DELETE FROM transcript_entries WHERE run_id = ?1",
                params![rid],
            )?;
            tx.execute(
                "DELETE FROM durable_messages WHERE run_id = ?1",
                params![rid],
            )?;
            tx.execute("DELETE FROM checkpoints WHERE run_id = ?1", params![rid])?;
            tx.execute(
                "DELETE FROM step_cycle_counters WHERE run_id = ?1",
                params![rid],
            )?;
            tx.execute(
                "DELETE FROM step_executions WHERE run_id = ?1",
                params![rid],
            )?;
            tx.execute(
                "DELETE FROM agent_instances WHERE seat_id IN (SELECT seat_id FROM seats WHERE run_id = ?1)",
                params![rid],
            )?;
            tx.execute("DELETE FROM seats WHERE run_id = ?1", params![rid])?;
        }
        // Pass 2: delete `bundle_runs` rows in child-before-parent order
        for rid in &ordered {
            tx.execute("DELETE FROM bundle_runs WHERE run_id = ?1", params![rid])?;
        }
        tx.commit()?;

        for rid in &ordered {
            let run_dir = self.data_dir.join("runs").join(rid);
            if run_dir.exists() {
                let _ = fs::remove_dir_all(&run_dir);
            }
        }
        Ok((ordered, all_seats))
    }

    /// Registers an Agent Instance occupying a Seat, storing only `sha256(seat_token)` (`SEC-04`).
    pub fn register_agent_instance(
        &mut self,
        seat_id: &str,
        harness: &str,
        raw_seat_token: &str,
    ) -> Result<String, StorageError> {
        let instance_id = format!("inst_{}", Uuid::now_v7().simple());
        let token_hash = sha256_hex(raw_seat_token.as_bytes());
        let ts = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO agent_instances
             (instance_id, seat_id, harness, seat_token_sha256, status, started_at)
             VALUES (?1,?2,?3,?4,'running',?5)",
            params![instance_id, seat_id, harness, token_hash, ts],
        )?;
        tx.execute(
            "UPDATE seats SET current_instance_id = ?2, current_harness = ?3, status = 'running', updated_at = ?4
             WHERE seat_id = ?1",
            params![seat_id, instance_id, harness, ts],
        )?;
        tx.commit()?;
        Ok(instance_id)
    }

    pub fn verify_seat_token(&self, seat_id: &str, raw_seat_token: &str) -> Result<Option<String>, StorageError> {
        let token_hash = sha256_hex(raw_seat_token.as_bytes());
        Ok(self
            .conn
            .query_row(
                "SELECT instance_id FROM agent_instances
                 WHERE seat_id = ?1 AND seat_token_sha256 = ?2 AND token_revoked_at IS NULL AND status IN ('starting','running')",
                params![seat_id, token_hash],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Persists a durable message idempotently (`true` if already recorded / deduplicated).
    pub fn record_message(&mut self, msg: &DurableMessage) -> Result<bool, StorageError> {
        let parts_json = serde_json::to_string(&msg.parts)?;
        let artifacts_json = serde_json::to_string(&msg.artifacts)?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO durable_messages
             (message_id, run_id, correlation_id, source_seat_id, destination_seat_id, type, delivery_status, idempotency_key, parts_json, artifacts_json, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                msg.message_id,
                msg.run_id,
                msg.correlation_id,
                msg.source_seat_id,
                msg.destination_seat_id,
                msg.msg_type.as_str(),
                msg.delivery_status.as_str(),
                msg.idempotency_key,
                parts_json,
                artifacts_json,
                msg.timestamp
            ],
        )?;
        Ok(inserted == 0)
    }

    pub fn poll_mailbox(&self, seat_id: &str) -> Result<Vec<Value>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT message_id, run_id, correlation_id, source_seat_id, destination_seat_id, type, delivery_status, parts_json, artifacts_json, created_at
             FROM durable_messages
             WHERE destination_seat_id = ?1 AND acked_at IS NULL
             ORDER BY created_at",
        )?;
        let rows = stmt.query_map(params![seat_id], |r| {
            let parts: Value = serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or(json!([]));
            let artifacts: Value =
                serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or(json!([]));
            Ok(json!({
                "message_id": r.get::<_, String>(0)?,
                "run_id": r.get::<_, String>(1)?,
                "correlation_id": r.get::<_, String>(2)?,
                "source_seat_id": r.get::<_, String>(3)?,
                "destination_seat_id": r.get::<_, String>(4)?,
                "type": r.get::<_, String>(5)?,
                "delivery_status": r.get::<_, String>(6)?,
                "parts": parts,
                "artifacts": artifacts,
                "timestamp": r.get::<_, String>(9)?,
            }))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn ack_message(&mut self, seat_id: &str, message_id: &str) -> Result<bool, StorageError> {
        let ts = now_rfc3339();
        let updated = self.conn.execute(
            "UPDATE durable_messages SET delivery_status = 'acknowledged', acked_at = ?3
             WHERE message_id = ?1 AND destination_seat_id = ?2 AND acked_at IS NULL",
            params![message_id, seat_id, ts],
        )?;
        Ok(updated > 0)
    }

    pub fn recover_unacked_outbox_count(&self) -> Result<i64, StorageError> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM durable_messages WHERE acked_at IS NULL",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn append_transcript(
        &mut self,
        run_id: &str,
        seat_id: &str,
        instance_id: Option<&str>,
        role: &str,
        content_text: &str,
        structured: &Value,
    ) -> Result<i64, StorageError> {
        let ts = now_rfc3339();
        let structured_json = serde_json::to_string(structured)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM transcript_entries WHERE seat_id = ?1",
            params![seat_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO transcript_entries
             (run_id, seat_id, instance_id, seq, role, content_text, structured_json, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![run_id, seat_id, instance_id, next_seq, role, content_text, structured_json, ts],
        )?;
        tx.commit()?;
        Ok(next_seq)
    }

    /// Always-on SQLite FTS5 keyword search (`CON-10`, `AT-08`).
    pub fn search_transcripts(
        &self,
        query: &str,
        run_id: Option<&str>,
    ) -> Result<Vec<Value>, StorageError> {
        let mut results = Vec::new();
        if let Some(rid) = run_id {
            let mut stmt = self.conn.prepare(
                "SELECT te.run_id, te.seat_id, te.seq, te.role, te.content_text, te.created_at
                 FROM transcript_entries_fts f
                 JOIN transcript_entries te ON te.entry_id = f.rowid
                 WHERE transcript_entries_fts MATCH ?1 AND te.run_id = ?2
                 ORDER BY te.created_at DESC LIMIT 50",
            )?;
            let rows = stmt.query_map(params![query, rid], |r| {
                Ok(json!({
                    "run_id": r.get::<_, String>(0)?,
                    "seat_id": r.get::<_, String>(1)?,
                    "seq": r.get::<_, i64>(2)?,
                    "role": r.get::<_, String>(3)?,
                    "content_text": r.get::<_, String>(4)?,
                    "timestamp": r.get::<_, String>(5)?,
                }))
            })?;
            for row in rows {
                results.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT te.run_id, te.seat_id, te.seq, te.role, te.content_text, te.created_at
                 FROM transcript_entries_fts f
                 JOIN transcript_entries te ON te.entry_id = f.rowid
                 WHERE transcript_entries_fts MATCH ?1
                 ORDER BY te.created_at DESC LIMIT 50",
            )?;
            let rows = stmt.query_map(params![query], |r| {
                Ok(json!({
                    "run_id": r.get::<_, String>(0)?,
                    "seat_id": r.get::<_, String>(1)?,
                    "seq": r.get::<_, i64>(2)?,
                    "role": r.get::<_, String>(3)?,
                    "content_text": r.get::<_, String>(4)?,
                    "timestamp": r.get::<_, String>(5)?,
                }))
            })?;
            for row in rows {
                results.push(row?);
            }
        }
        Ok(results)
    }

    /// Atomic write-then-rename artifact persistence (`runs/<run_id>/artifacts/<name>`, `ADR-0014`).
    pub fn write_artifact(
        &mut self,
        run_id: &str,
        step_id: Option<&str>,
        name: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<ArtifactRef, StorageError> {
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            return Err(StorageError::InvalidArtifactName(name.to_string()));
        }
        let artifact_id = format!("art_{}", Uuid::now_v7().simple());
        let artifacts_dir = self.data_dir.join("runs").join(run_id).join("artifacts");
        let tmp_dir = artifacts_dir.join(".tmp");
        fs::create_dir_all(&tmp_dir)?;

        let tmp_path = tmp_dir.join(format!("{artifact_id}.tmp"));
        let final_path = artifacts_dir.join(name);
        {
            let mut f = File::create(&tmp_path)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp_path, &final_path)?;

        let digest = sha256_hex(bytes);
        let size_bytes = bytes.len() as u64;
        let ts = now_rfc3339();
        self.conn.execute(
            "INSERT INTO artifacts
             (artifact_id, run_id, step_id, name, relative_path, mime_type, sha256, size_bytes, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(run_id, relative_path) DO UPDATE SET
               artifact_id = excluded.artifact_id,
               step_id = excluded.step_id,
               mime_type = excluded.mime_type,
               sha256 = excluded.sha256,
               size_bytes = excluded.size_bytes,
               created_at = excluded.created_at",
            params![
                artifact_id,
                run_id,
                step_id,
                name,
                name,
                mime_type,
                digest,
                size_bytes as i64,
                ts
            ],
        )?;

        Ok(ArtifactRef {
            artifact_id,
            name: name.to_string(),
            mime_type: mime_type.to_string(),
            uri: format!("artifact://{run_id}/{name}"),
            sha256: Some(digest),
            size_bytes: Some(size_bytes),
        })
    }

    pub fn list_runs(&self, limit: i64) -> Result<Vec<Value>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT r.run_id, r.bundle_id, r.bundle_version, r.parent_run_id, r.status,
                    r.created_at, r.ended_at, COALESCE(b.name, r.bundle_id), r.inputs_json
             FROM bundle_runs r
             LEFT JOIN agent_bundles b
               ON b.bundle_id = r.bundle_id AND b.version = r.bundle_version
             ORDER BY r.created_at DESC LIMIT ?1",
        )?;
        let base_runs: Vec<(String, String, String, Option<String>, String, String, Option<String>, String, String)> = stmt
            .query_map(params![limit], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        let mut step_stmt = self.conn.prepare(
            "SELECT step_id, branch_id, kind, status, seat_id, child_run_id, last_error_json
             FROM step_executions
             WHERE run_id = ?1 AND kind != 'parallel'
             ORDER BY rowid ASC",
        )?;

        let mut out = Vec::with_capacity(base_runs.len());
        for (run_id, bundle_id, bundle_version, parent_run_id, status, created_at, ended_at, bundle_name, inputs_json) in base_runs {
            let inputs_val: Value = serde_json::from_str(&inputs_json).unwrap_or_else(|_| json!({}));
            let task_summary = summarize_run_task_short(&inputs_val);
            let mut tasks: Vec<Value> = Vec::new();
            let mut interactive_seat_id: Option<String> = None;
            let mut interactive_step_id: Option<String> = None;
            let coord_sid = format!("{run_id}:coordinator");
            let coord_status: Option<String> = self
                .conn
                .query_row(
                    "SELECT status FROM seats WHERE seat_id = ?1",
                    params![&coord_sid],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(cstatus) = coord_status {
                tasks.push(json!({
                    "step_id": "coordinator",
                    "branch_id": "",
                    "label": "★ coordinator",
                    "kind": "coordinator",
                    "status": cstatus,
                    "seat_id": coord_sid,
                    "child_run_id": Value::Null,
                    "interactive": false,
                }));
            }
            let step_tasks: Vec<Value> = step_stmt
                .query_map(params![&run_id], |r| {
                    let step_id: String = r.get(0)?;
                    let branch_id: String = r.get(1)?;
                    let kind: String = r.get(2)?;
                    let sstatus: String = r.get(3)?;
                    let seat_id: Option<String> = r.get(4)?;
                    let child_run_id: Option<String> = r.get(5)?;
                    let err_json: Option<String> = r.get(6)?;
                    let interactive = err_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|v| v.get("interactive").and_then(|b| b.as_bool()))
                        .unwrap_or(false)
                        && sstatus == "waiting";
                    let label = if branch_id.is_empty() {
                        step_id.clone()
                    } else {
                        branch_id.clone()
                    };
                    Ok(json!({
                        "step_id": step_id,
                        "branch_id": branch_id,
                        "label": label,
                        "kind": kind,
                        "status": sstatus,
                        "seat_id": seat_id,
                        "child_run_id": child_run_id,
                        "interactive": interactive,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for t in &step_tasks {
                if t["interactive"].as_bool() == Some(true) && interactive_seat_id.is_none() {
                    interactive_seat_id = t["seat_id"].as_str().map(String::from);
                    interactive_step_id = t["step_id"].as_str().map(String::from);
                }
            }
            tasks.extend(step_tasks);
            out.push(json!({
                "run_id": run_id,
                "bundle_id": bundle_id,
                "bundle_name": bundle_name,
                "bundle_version": bundle_version,
                "parent_run_id": parent_run_id,
                "status": status,
                "task_summary": task_summary,
                "interactive": interactive_seat_id.is_some(),
                "interactive_seat_id": interactive_seat_id,
                "interactive_step_id": interactive_step_id,
                "created_at": created_at,
                "ended_at": ended_at,
                "tasks": tasks,
            }));
        }
        Ok(out)
    }

    pub fn get_bundle_source_yaml(
        &self,
        bundle_id: &str,
        version: Option<&str>,
    ) -> Result<(String, String), StorageError> {
        let row: Option<(String, String)> = if let Some(v) = version {
            self.conn
                .query_row(
                    "SELECT version, source_yaml FROM agent_bundles WHERE bundle_id = ?1 AND version = ?2",
                    params![bundle_id, v],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
        } else {
            self.conn
                .query_row(
                    "SELECT version, source_yaml FROM agent_bundles WHERE bundle_id = ?1 ORDER BY created_at DESC LIMIT 1",
                    params![bundle_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
        };
        row.ok_or_else(|| StorageError::NotFound(format!("bundle '{bundle_id}'")))
    }

    pub fn update_run_status(
        &mut self,
        run_id: &str,
        status: &str,
        outputs: Option<&Value>,
        error: Option<&Value>,
    ) -> Result<(), StorageError> {
        let ts = now_rfc3339();
        let outputs_json = outputs.map(serde_json::to_string).transpose()?;
        let error_json = error.map(serde_json::to_string).transpose()?;
        let is_terminal = matches!(status, "completed" | "failed" | "cancelled");
        if status == "running" {
            self.conn.execute(
                "UPDATE bundle_runs SET status = ?2, started_at = COALESCE(started_at, ?3), updated_at = ?3 WHERE run_id = ?1",
                params![run_id, status, ts],
            )?;
        } else if is_terminal {
            self.conn.execute(
                "UPDATE bundle_runs SET status = ?2, outputs_json = COALESCE(?3, outputs_json), error_json = COALESCE(?4, error_json), ended_at = ?5, updated_at = ?5 WHERE run_id = ?1",
                params![run_id, status, outputs_json, error_json, ts],
            )?;
        } else {
            self.conn.execute(
                "UPDATE bundle_runs SET status = ?2, updated_at = ?3 WHERE run_id = ?1",
                params![run_id, status, ts],
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_step_execution(
        &mut self,
        run_id: &str,
        step_id: &str,
        branch_id: &str,
        status: &str,
        attempt_count: Option<i64>,
        worktree_path: Option<&str>,
        child_run_id: Option<&str>,
        outputs: Option<&Value>,
        error: Option<&Value>,
    ) -> Result<(), StorageError> {
        let ts = now_rfc3339();
        let outputs_json = outputs.map(serde_json::to_string).transpose()?;
        let error_json = error.map(serde_json::to_string).transpose()?;
        let ended = if matches!(status, "passed" | "rejected" | "failed" | "cancelled") {
            Some(ts.clone())
        } else {
            None
        };
        self.conn.execute(
            "UPDATE step_executions
             SET status = ?4,
                 attempt_count = COALESCE(?5, attempt_count),
                 worktree_path = COALESCE(?6, worktree_path),
                 child_run_id = COALESCE(?7, child_run_id),
                 outputs_json = COALESCE(?8, outputs_json),
                 last_error_json = COALESCE(?9, last_error_json),
                 started_at = CASE WHEN ?4 = 'running' THEN COALESCE(started_at, ?10) ELSE started_at END,
                 ended_at = COALESCE(?11, ended_at),
                 updated_at = ?10
             WHERE run_id = ?1 AND step_id = ?2 AND branch_id = ?3",
            params![
                run_id,
                step_id,
                branch_id,
                status,
                attempt_count,
                worktree_path,
                child_run_id,
                outputs_json,
                error_json,
                ts,
                ended
            ],
        )?;
        Ok(())
    }

    pub fn record_checkpoint(
        &mut self,
        run_id: &str,
        current_step_id: Option<&str>,
        run_status: &str,
        state: &Value,
    ) -> Result<i64, StorageError> {
        let ts = now_rfc3339();
        let chk_id = format!("chk_{}", Uuid::now_v7().simple());
        let state_json = serde_json::to_string(state)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM checkpoints WHERE run_id = ?1",
            params![run_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO checkpoints (checkpoint_id, run_id, seq, current_step_id, run_status, state_json, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![chk_id, run_id, next_seq, current_step_id, run_status, state_json, ts],
        )?;
        tx.commit()?;
        Ok(next_seq)
    }

    /// Atomically increments a runtime-owned cycle counter (`ADR-0012`).
    /// Returns `(new_iterations, max_iterations, on_exhausted)`.
    pub fn increment_cycle_counter(
        &mut self,
        run_id: &str,
        source_step_id: &str,
        trigger: &str,
        target_step_id: &str,
    ) -> Result<(i64, i64, String), StorageError> {
        let ts = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE step_cycle_counters
             SET iterations = iterations + 1, updated_at = ?5
             WHERE run_id = ?1 AND source_step_id = ?2 AND trigger = ?3 AND target_step_id = ?4",
            params![run_id, source_step_id, trigger, target_step_id, ts],
        )?;
        let res: (i64, i64, String) = tx.query_row(
            "SELECT iterations, max_iterations, on_exhausted FROM step_cycle_counters
             WHERE run_id = ?1 AND source_step_id = ?2 AND trigger = ?3 AND target_step_id = ?4",
            params![run_id, source_step_id, trigger, target_step_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        tx.commit()?;
        Ok(res)
    }

    pub fn list_seats(&self, run_id: &str) -> Result<Vec<Value>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT seat_id, role, current_instance_id, current_harness, worktree_path, status, display_status
             FROM seats WHERE run_id = ?1 ORDER BY seat_id",
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(json!({
                "seat_id": r.get::<_, String>(0)?,
                "role": r.get::<_, String>(1)?,
                "current_instance_id": r.get::<_, Option<String>>(2)?,
                "current_harness": r.get::<_, Option<String>>(3)?,
                "worktree_path": r.get::<_, Option<String>>(4)?,
                "status": r.get::<_, String>(5)?,
                "display_status": r.get::<_, Option<String>>(6)?,
            }))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn get_seat(&self, seat_id: &str) -> Result<Value, StorageError> {
        self.conn
            .query_row(
                "SELECT run_id, role, current_instance_id, current_harness, worktree_path, status
                 FROM seats WHERE seat_id = ?1",
                params![seat_id],
                |r| {
                    Ok(json!({
                        "seat_id": seat_id,
                        "run_id": r.get::<_, String>(0)?,
                        "role": r.get::<_, String>(1)?,
                        "current_instance_id": r.get::<_, Option<String>>(2)?,
                        "current_harness": r.get::<_, Option<String>>(3)?,
                        "worktree_path": r.get::<_, Option<String>>(4)?,
                        "status": r.get::<_, String>(5)?,
                    }))
                },
            )
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("seat '{seat_id}'")))
    }

    pub fn ensure_delegate_seat(
        &mut self,
        run_id: &str,
        seat_id: &str,
        role: &str,
        harness: &str,
        worktree_path: Option<&str>,
    ) -> Result<(), StorageError> {
        let ts = now_rfc3339();
        self.conn.execute(
            "INSERT OR IGNORE INTO seats (seat_id, run_id, role, current_harness, worktree_path, status, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,'running',?6,?6)",
            params![seat_id, run_id, role, harness, worktree_path, ts],
        )?;
        Ok(())
    }

    pub fn update_seat_state(
        &mut self,
        seat_id: &str,
        status: &str,
        harness: Option<&str>,
        worktree_path: Option<&str>,
    ) -> Result<(), StorageError> {
        let ts = now_rfc3339();
        self.conn.execute(
            "UPDATE seats
             SET status = ?2,
                 current_harness = COALESCE(?3, current_harness),
                 worktree_path = COALESCE(?4, worktree_path),
                 updated_at = ?5
             WHERE seat_id = ?1",
            params![seat_id, status, harness, worktree_path, ts],
        )?;
        Ok(())
    }

    pub fn update_instance_session(
        &mut self,
        instance_id: &str,
        native_session_id: Option<&str>,
        status: &str,
    ) -> Result<(), StorageError> {
        let ts = now_rfc3339();
        let ended = if matches!(status, "exited" | "crashed" | "terminated" | "swapped") {
            Some(ts.clone())
        } else {
            None
        };
        self.conn.execute(
            "UPDATE agent_instances
             SET native_session_id = COALESCE(?2, native_session_id),
                 status = ?3,
                 ended_at = COALESCE(?4, ended_at)
             WHERE instance_id = ?1",
            params![instance_id, native_session_id, status, ended],
        )?;
        Ok(())
    }

    /// Atomically swaps the harness occupying a Seat, revoking the previous `seat_token` (`AT-04`).
    pub fn swap_seat_harness(
        &mut self,
        seat_id: &str,
        new_harness: &str,
        new_raw_token: &str,
    ) -> Result<(Option<String>, String), StorageError> {
        let ts = now_rfc3339();
        let new_inst = format!("inst_{}", Uuid::now_v7().simple());
        let token_hash = sha256_hex(new_raw_token.as_bytes());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prev_harness: Option<String> = tx
            .query_row(
                "SELECT current_harness FROM seats WHERE seat_id = ?1",
                params![seat_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("seat '{seat_id}'")))?;

        tx.execute(
            "UPDATE agent_instances
             SET status = 'swapped', token_revoked_at = ?2, ended_at = COALESCE(ended_at, ?2)
             WHERE seat_id = ?1 AND token_revoked_at IS NULL",
            params![seat_id, ts],
        )?;
        tx.execute(
            "INSERT INTO agent_instances
             (instance_id, seat_id, harness, seat_token_sha256, status, started_at)
             VALUES (?1,?2,?3,?4,'running',?5)",
            params![new_inst, seat_id, new_harness, token_hash, ts],
        )?;
        tx.execute(
            "UPDATE seats SET current_instance_id = ?2, current_harness = ?3, status = 'idle', updated_at = ?4
             WHERE seat_id = ?1",
            params![seat_id, new_inst, new_harness, ts],
        )?;
        tx.commit()?;
        Ok((prev_harness, new_inst))
    }

    pub fn list_seat_transcripts(&self, seat_id: &str) -> Result<Vec<Value>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, role, content_text, structured_json, created_at
             FROM transcript_entries WHERE seat_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![seat_id], |r| {
            let structured: Value =
                serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(json!({}));
            Ok(json!({
                "seq": r.get::<_, i64>(0)?,
                "role": r.get::<_, String>(1)?,
                "content_text": r.get::<_, String>(2)?,
                "structured": structured,
                "timestamp": r.get::<_, String>(4)?,
            }))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn list_artifacts(&self, run_id: &str) -> Result<Vec<Value>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT artifact_id, step_id, name, relative_path, mime_type, sha256, size_bytes, created_at
             FROM artifacts WHERE run_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(json!({
                "artifact_id": r.get::<_, String>(0)?,
                "step_id": r.get::<_, Option<String>>(1)?,
                "name": r.get::<_, String>(2)?,
                "relative_path": r.get::<_, String>(3)?,
                "mime_type": r.get::<_, String>(4)?,
                "sha256": r.get::<_, String>(5)?,
                "size_bytes": r.get::<_, i64>(6)?,
                "created_at": r.get::<_, String>(7)?,
            }))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_escalation_or_approval(
        &mut self,
        kind: &str,
        run_id: &str,
        step_id: Option<&str>,
        seat_id: Option<&str>,
        correlation_id: &str,
        target_scope: &str,
        prompt: &Value,
    ) -> Result<String, StorageError> {
        let record_id = format!(
            "{}_{}",
            if kind == "approval" { "appr" } else { "esc" },
            Uuid::now_v7().simple()
        );
        let ts = now_rfc3339();
        let prompt_json = serde_json::to_string(prompt)?;
        self.conn.execute(
            "INSERT INTO approvals_and_escalations
             (record_id, kind, run_id, step_id, seat_id, correlation_id, target_scope, status, prompt_json, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'pending',?8,?9)",
            params![
                record_id,
                kind,
                run_id,
                step_id,
                seat_id,
                correlation_id,
                target_scope,
                prompt_json,
                ts
            ],
        )?;
        Ok(record_id)
    }

    pub fn list_records(
        &self,
        kind: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<Value>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT record_id, kind, run_id, step_id, seat_id, correlation_id, target_scope, status, prompt_json, resolution_json, created_at, resolved_at
             FROM approvals_and_escalations
             WHERE (?1 IS NULL OR kind = ?1) AND (?2 IS NULL OR status = ?2)
             ORDER BY created_at DESC LIMIT 100",
        )?;
        let rows = stmt.query_map(params![kind, status], |r| {
            let prompt: Value = serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or(json!({}));
            let res: Option<Value> = r
                .get::<_, Option<String>>(9)?
                .and_then(|s| serde_json::from_str(&s).ok());
            Ok(json!({
                "record_id": r.get::<_, String>(0)?,
                "kind": r.get::<_, String>(1)?,
                "run_id": r.get::<_, String>(2)?,
                "step_id": r.get::<_, Option<String>>(3)?,
                "seat_id": r.get::<_, Option<String>>(4)?,
                "correlation_id": r.get::<_, String>(5)?,
                "target_scope": r.get::<_, String>(6)?,
                "status": r.get::<_, String>(7)?,
                "prompt": prompt,
                "resolution": res,
                "created_at": r.get::<_, String>(10)?,
                "resolved_at": r.get::<_, Option<String>>(11)?,
            }))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn resolve_record(
        &mut self,
        record_id: &str,
        new_status: &str,
        resolution: &Value,
    ) -> Result<Value, StorageError> {
        let ts = now_rfc3339();
        let res_json = serde_json::to_string(resolution)?;
        let updated = self.conn.execute(
            "UPDATE approvals_and_escalations
             SET status = ?2, resolution_json = ?3, resolved_at = ?4
             WHERE record_id = ?1 AND status = 'pending'",
            params![record_id, new_status, res_json, ts],
        )?;
        if updated == 0 {
            return Err(StorageError::NotFound(format!(
                "pending record '{record_id}'"
            )));
        }
        let rec: Value = self.conn.query_row(
            "SELECT kind, run_id, step_id, seat_id, correlation_id, prompt_json
             FROM approvals_and_escalations WHERE record_id = ?1",
            params![record_id],
            |r| {
                Ok(json!({
                    "record_id": record_id,
                    "kind": r.get::<_, String>(0)?,
                    "run_id": r.get::<_, String>(1)?,
                    "step_id": r.get::<_, Option<String>>(2)?,
                    "seat_id": r.get::<_, Option<String>>(3)?,
                    "correlation_id": r.get::<_, String>(4)?,
                    "prompt": serde_json::from_str::<Value>(&r.get::<_, String>(5)?).unwrap_or(json!({})),
                    "status": new_status,
                    "resolution": resolution,
                }))
            },
        )?;
        Ok(rec)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_trace_span(
        &mut self,
        trace_id: &str,
        parent_span_id: Option<&str>,
        bundle_id: Option<&str>,
        bundle_version: Option<&str>,
        run_id: Option<&str>,
        seat_id: Option<&str>,
        agent: Option<&str>,
        correlation_id: Option<&str>,
        kind: &str,
        name: &str,
        status: &str,
        latency_ms: Option<i64>,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        cost_usd: Option<f64>,
        attributes: &Value,
    ) -> Result<String, StorageError> {
        let span_id = format!("sp_{}", Uuid::now_v7().simple());
        let ts = now_rfc3339();
        let attr_json = serde_json::to_string(attributes)?;
        self.conn.execute(
            "INSERT INTO local_traces
             (span_id, trace_id, parent_span_id, bundle_id, bundle_version, run_id, seat_id, agent, correlation_id, kind, name, status, latency_ms, input_tokens, output_tokens, cost_usd, attributes_json, started_at, ended_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?18)",
            params![
                span_id,
                trace_id,
                parent_span_id,
                bundle_id,
                bundle_version,
                run_id,
                seat_id,
                agent,
                correlation_id,
                kind,
                name,
                status,
                latency_ms,
                input_tokens,
                output_tokens,
                cost_usd,
                attr_json,
                ts
            ],
        )?;
        Ok(span_id)
    }

    pub fn list_traces(
        &self,
        run_id: Option<&str>,
        bundle_id: Option<&str>,
    ) -> Result<Vec<Value>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT span_id, trace_id, bundle_id, bundle_version, run_id, seat_id, agent, kind, name, status, latency_ms, input_tokens, output_tokens, cost_usd, attributes_json, started_at
             FROM local_traces
             WHERE (?1 IS NULL OR run_id = ?1) AND (?2 IS NULL OR bundle_id = ?2)
             ORDER BY started_at DESC LIMIT 1000",
        )?;
        let rows = stmt.query_map(params![run_id, bundle_id], |r| {
            Ok(json!({
                "span_id": r.get::<_, String>(0)?,
                "trace_id": r.get::<_, String>(1)?,
                "bundle_id": r.get::<_, Option<String>>(2)?,
                "bundle_version": r.get::<_, Option<String>>(3)?,
                "run_id": r.get::<_, Option<String>>(4)?,
                "seat_id": r.get::<_, Option<String>>(5)?,
                "agent": r.get::<_, Option<String>>(6)?,
                "kind": r.get::<_, String>(7)?,
                "name": r.get::<_, String>(8)?,
                "status": r.get::<_, String>(9)?,
                "latency_ms": r.get::<_, Option<i64>>(10)?,
                "input_tokens": r.get::<_, Option<i64>>(11)?,
                "output_tokens": r.get::<_, Option<i64>>(12)?,
                "cost_usd": r.get::<_, Option<f64>>(13)?,
                "attributes": serde_json::from_str::<Value>(&r.get::<_, String>(14)?).unwrap_or(json!({})),
                "started_at": r.get::<_, String>(15)?,
            }))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn get_step_executions_full(&self, run_id: &str) -> Result<Vec<Value>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT step_id, branch_id, kind, status, seat_id, worktree_path, child_run_id, attempt_count, outputs_json, last_error_json
             FROM step_executions WHERE run_id = ?1 ORDER BY step_id, branch_id",
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            let outputs: Option<Value> = r
                .get::<_, Option<String>>(8)?
                .and_then(|s| serde_json::from_str(&s).ok());
            let last_error: Option<Value> = r
                .get::<_, Option<String>>(9)?
                .and_then(|s| serde_json::from_str(&s).ok());
            Ok(json!({
                "step_id": r.get::<_, String>(0)?,
                "branch_id": r.get::<_, String>(1)?,
                "kind": r.get::<_, String>(2)?,
                "status": r.get::<_, String>(3)?,
                "seat_id": r.get::<_, Option<String>>(4)?,
                "worktree_path": r.get::<_, Option<String>>(5)?,
                "child_run_id": r.get::<_, Option<String>>(6)?,
                "attempt_count": r.get::<_, i64>(7)?,
                "outputs": outputs,
                "last_error": last_error,
            }))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn get_latest_native_session(&self, seat_id: &str) -> Result<Option<String>, StorageError> {
        Ok(self
            .conn
            .query_row(
                "SELECT native_session_id FROM agent_instances
                 WHERE seat_id = ?1 AND native_session_id IS NOT NULL
                 ORDER BY started_at DESC LIMIT 1",
                params![seat_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Renames an Agent Bundle's display name in the local Bundle Registry while preserving
    /// its immutable `source_yaml` / `content_sha256` contract.
    pub fn rename_bundle(
        &mut self,
        bundle_id: &str,
        version: Option<&str>,
        new_name: &str,
    ) -> Result<BundleSummary, StorageError> {
        let trimmed = new_name.trim();
        let target_ver = match version {
            Some(v) => v.to_string(),
            None => self.get_bundle(bundle_id, None)?.0,
        };
        let updated = self.conn.execute(
            "UPDATE agent_bundles SET name = ?3 WHERE bundle_id = ?1 AND version = ?2",
            params![bundle_id, target_ver, trimmed],
        )?;
        if updated == 0 {
            return Err(StorageError::NotFound(format!(
                "bundle '{bundle_id}@{target_ver}'"
            )));
        }
        let row = self.conn.query_row(
            "SELECT bundle_id, version, name, description, invocation_criteria, tags_json
             FROM agent_bundles WHERE bundle_id = ?1 AND version = ?2",
            params![bundle_id, target_ver],
            |r| {
                let tags_raw: String = r.get(5)?;
                let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
                Ok(BundleSummary {
                    bundle_id: r.get(0)?,
                    version: r.get(1)?,
                    name: r.get(2)?,
                    description: r.get(3)?,
                    invocation_criteria: r.get(4)?,
                    tags,
                })
            },
        )?;
        Ok(row)
    }

    /// Deletes a registered Agent Bundle (either a specific version or all versions of `bundle_id`).
    /// If `force == false` and Bundle Runs reference the target version(s), returns `StorageError::Conflict`.
    /// If `force == true`, deletes referencing runs first. Automatically clears `default_bundle` if removed.
    pub fn delete_bundle(
        &mut self,
        bundle_id: &str,
        version: Option<&str>,
        force: bool,
    ) -> Result<(Vec<String>, Vec<String>), StorageError> {
        let versions: Vec<String> = if let Some(v) = version {
            let exists: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM agent_bundles WHERE bundle_id = ?1 AND version = ?2",
                params![bundle_id, v],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Err(StorageError::NotFound(format!("bundle '{bundle_id}@{v}'")));
            }
            vec![v.to_string()]
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT version FROM agent_bundles WHERE bundle_id = ?1")?;
            let list: Vec<String> = stmt
                .query_map(params![bundle_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            if list.is_empty() {
                return Err(StorageError::NotFound(format!("bundle '{bundle_id}'")));
            }
            list
        };

        let mut deleted_runs = Vec::new();
        for ver in &versions {
            let mut rstmt = self.conn.prepare(
                "SELECT run_id FROM bundle_runs WHERE bundle_id = ?1 AND bundle_version = ?2",
            )?;
            let run_ids: Vec<String> = rstmt
                .query_map(params![bundle_id, ver], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(rstmt);

            if !run_ids.is_empty() {
                if !force {
                    return Err(StorageError::Conflict(format!(
                        "bundle '{bundle_id}@{ver}' is referenced by {} run(s); delete those runs first or pass force=true",
                        run_ids.len()
                    )));
                }
                for rid in run_ids {
                    if let Ok((d_runs, _)) = self.delete_bundle_run(&rid) {
                        deleted_runs.extend(d_runs);
                    }
                }
            }
        }

        let mut deleted_bundles = Vec::new();
        for ver in &versions {
            self.conn.execute(
                "DELETE FROM agent_bundles WHERE bundle_id = ?1 AND version = ?2",
                params![bundle_id, ver],
            )?;
            deleted_bundles.push(format!("{bundle_id}@{ver}"));
        }

        // If no versions of this bundle remain and it was the default bundle, clear `default_bundle`.
        let remaining: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM agent_bundles WHERE bundle_id = ?1",
            params![bundle_id],
            |r| r.get(0),
        )?;
        if remaining == 0
            && self.get_default_bundle()?.as_deref() == Some(bundle_id)
        {
            let _ = self.save_settings(&json!({ "default_bundle": Value::Null }));
        }

        Ok((deleted_bundles, deleted_runs))
    }

    /// Removes all registered Agent Bundles from the local catalog.
    pub fn clear_all_bundles(
        &mut self,
        force: bool,
    ) -> Result<(Vec<String>, Vec<String>), StorageError> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT bundle_id FROM agent_bundles ORDER BY bundle_id ASC")?;
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        if !force {
            let run_count: i64 =
                self.conn
                    .query_row("SELECT COUNT(*) FROM bundle_runs", [], |r| r.get(0))?;
            if run_count > 0 {
                return Err(StorageError::Conflict(format!(
                    "catalog has {run_count} persisted run(s); delete runs first or pass --force"
                )));
            }
        }

        let mut deleted_bundles = Vec::new();
        let mut deleted_runs = Vec::new();
        for bid in ids {
            let (db, dr) = self.delete_bundle(&bid, None, force)?;
            deleted_bundles.extend(db);
            deleted_runs.extend(dr);
        }
        let _ = self.save_settings(&json!({ "default_bundle": Value::Null }));
        Ok((deleted_bundles, deleted_runs))
    }

    pub fn get_default_bundle(&self) -> Result<Option<String>, StorageError> {
        let s = self.load_settings()?;
        Ok(s["default_bundle"]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(String::from))
    }

    pub fn set_default_bundle(
        &self,
        bundle_id: Option<&str>,
    ) -> Result<Option<String>, StorageError> {
        match bundle_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(bid) => {
                // Validate bundle exists in registry
                let _ = self.get_bundle(bid, None)?;
                self.save_settings(&json!({ "default_bundle": bid }))?;
                Ok(Some(bid.to_string()))
            }
            None => {
                self.save_settings(&json!({ "default_bundle": Value::Null }))?;
                Ok(None)
            }
        }
    }

    pub fn load_settings(&self) -> Result<Value, StorageError> {
        let mut defaults = json!({
            "theme": "midnight_cyan",
            "orchestrator_harness": "codex",
            "orchestrator_model": "default",
            "orchestrator_reasoning_effort": "default",
            "worker_harness_override": "default",
            "animation_mode": "smooth",
            "default_bundle": Value::Null,
            "semantic_memory_enabled": false,
            "memory_retention_days": 90,
            "cron_scheduler_enabled": false,
            "endpoints": [],
            "harness_profiles": default_builtin_harness_profiles(),
        });
        let path = self.data_dir.join("settings.json");
        if path.exists() {
            let raw = fs::read_to_string(&path)?;
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw)
                && let (Some(def_map), Some(parsed_map)) =
                    (defaults.as_object_mut(), parsed.as_object())
            {
                for (k, v) in parsed_map {
                    def_map.insert(k.clone(), v.clone());
                }
            }
        }
        // Ensure built-in profiles (`codex`, `opencode`, `mock`) are always available
        // alongside any user-defined profiles (while preserving user overrides of built-ins).
        let mut profiles: Vec<HarnessProfile> = defaults
            .get("harness_profiles")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        for builtin in default_builtin_harness_profiles() {
            if !profiles.iter().any(|p| p.name == builtin.name) {
                profiles.push(builtin);
            }
        }
        defaults["harness_profiles"] = serde_json::to_value(&profiles)?;
        if !defaults["endpoints"].is_array() {
            defaults["endpoints"] = json!([]);
        }
        Ok(defaults)
    }

    pub fn list_endpoints(&self) -> Result<Vec<InferenceEndpoint>, StorageError> {
        let s = self.load_settings()?;
        Ok(serde_json::from_value(s["endpoints"].clone()).unwrap_or_default())
    }

    pub fn upsert_endpoint(
        &self,
        mut ep: InferenceEndpoint,
    ) -> Result<InferenceEndpoint, StorageError> {
        ep.id = ep.id.trim().to_string();
        ep.base_url = ep.base_url.trim().to_string();
        if ep.id.is_empty() {
            return Err(StorageError::Conflict("endpoint id cannot be empty".into()));
        }
        if ep.label.trim().is_empty() {
            ep.label = ep.id.clone();
        }
        if ep.wire_api.trim().is_empty() {
            ep.wire_api = "responses".to_string();
        }
        if !SUPPORTED_WIRE_APIS.contains(&ep.wire_api.as_str()) {
            return Err(StorageError::Conflict(format!(
                "unsupported wire_api '{}'; expected one of {:?}",
                ep.wire_api, SUPPORTED_WIRE_APIS
            )));
        }
        let mut eps = self.list_endpoints()?;
        if let Some(existing) = eps.iter_mut().find(|e| e.id == ep.id) {
            *existing = ep.clone();
        } else {
            eps.push(ep.clone());
        }
        self.save_settings(&json!({ "endpoints": eps }))?;
        Ok(ep)
    }

    pub fn delete_endpoint(&self, id: &str) -> Result<bool, StorageError> {
        let profiles = self.list_harness_profiles()?;
        let used_by: Vec<&str> = profiles
            .iter()
            .filter(|p| p.endpoint_id.as_deref() == Some(id))
            .map(|p| p.name.as_str())
            .collect();
        if !used_by.is_empty() {
            return Err(StorageError::Conflict(format!(
                "endpoint '{id}' is referenced by harness profile(s): {}",
                used_by.join(", ")
            )));
        }
        let mut eps = self.list_endpoints()?;
        let before = eps.len();
        eps.retain(|e| e.id != id);
        if eps.len() == before {
            return Err(StorageError::NotFound(format!("endpoint '{id}'")));
        }
        self.save_settings(&json!({ "endpoints": eps }))?;
        Ok(true)
    }

    pub fn list_harness_profiles(&self) -> Result<Vec<HarnessProfile>, StorageError> {
        let s = self.load_settings()?;
        Ok(serde_json::from_value(s["harness_profiles"].clone())
            .unwrap_or_else(|_| default_builtin_harness_profiles()))
    }

    pub fn upsert_harness_profile(
        &self,
        mut profile: HarnessProfile,
    ) -> Result<HarnessProfile, StorageError> {
        profile.name = profile.name.trim().to_string();
        profile.provider = profile.provider.trim().to_string();
        profile.auth_mode = profile.auth_mode.trim().to_string();
        if profile.name.is_empty() || profile.name == "default" {
            return Err(StorageError::Conflict(
                "harness profile name cannot be empty or 'default'".into(),
            ));
        }
        if !SUPPORTED_HARNESS_PROVIDERS.contains(&profile.provider.as_str()) {
            return Err(StorageError::Conflict(format!(
                "unsupported provider '{}'; expected one of {:?}",
                profile.provider, SUPPORTED_HARNESS_PROVIDERS
            )));
        }
        if !matches!(profile.auth_mode.as_str(), "subscription" | "endpoint") {
            return Err(StorageError::Conflict(format!(
                "unsupported auth_mode '{}'; expected 'subscription' or 'endpoint'",
                profile.auth_mode
            )));
        }
        if profile.auth_mode == "subscription" {
            profile.endpoint_id = None;
        } else if let Some(ref eid) = profile.endpoint_id {
            let eps = self.list_endpoints()?;
            if !eps.iter().any(|e| &e.id == eid) {
                return Err(StorageError::NotFound(format!(
                    "endpoint '{eid}' (register it first via `lattice endpoint add {eid} --base-url ...`)"
                )));
            }
        }
        let mut profiles = self.list_harness_profiles()?;
        if let Some(existing) = profiles.iter_mut().find(|p| p.name == profile.name) {
            *existing = profile.clone();
        } else {
            profiles.push(profile.clone());
        }
        self.save_settings(&json!({ "harness_profiles": profiles }))?;
        Ok(profile)
    }

    pub fn delete_harness_profile(&self, name: &str) -> Result<bool, StorageError> {
        if BUILTIN_HARNESS_PROFILES.contains(&name) {
            return Err(StorageError::Conflict(format!(
                "cannot delete built-in harness profile '{name}' (you can still customize it via upsert)"
            )));
        }
        let mut profiles = self.list_harness_profiles()?;
        let before = profiles.len();
        profiles.retain(|p| p.name != name);
        if profiles.len() == before {
            return Err(StorageError::NotFound(format!("harness profile '{name}'")));
        }
        let mut patch = json!({ "harness_profiles": profiles });
        let cur = self.load_settings()?;
        if cur["orchestrator_harness"].as_str() == Some(name) {
            patch["orchestrator_harness"] = json!("codex");
        }
        if cur["worker_harness_override"].as_str() == Some(name) {
            patch["worker_harness_override"] = json!("default");
        }
        self.save_settings(&patch)?;
        Ok(true)
    }

    pub fn resolve_harness(&self, name: &str) -> Result<ResolvedHarnessConfig, StorageError> {
        let eps = self.list_endpoints()?;
        let profiles = self.list_harness_profiles()?;
        Ok(resolve_harness_profile(name, &eps, &profiles))
    }

    pub fn save_settings(&self, patch: &Value) -> Result<Value, StorageError> {
        let mut current = self.load_settings()?;
        if let (Some(cur_map), Some(patch_map)) = (current.as_object_mut(), patch.as_object()) {
            for (k, v) in patch_map {
                cur_map.insert(k.clone(), v.clone());
            }
        }
        let path = self.data_dir.join("settings.json");
        let tmp = self.data_dir.join(".settings.json.tmp");
        let bytes = serde_json::to_vec_pretty(&current)?;
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        Ok(current)
    }
    pub fn semantic_memory_enabled(&self) -> bool {
        self.load_settings()
            .ok()
            .and_then(|s| s["semantic_memory_enabled"].as_bool())
            .unwrap_or(false)
    }

    pub fn memory_retention_days(&self) -> u32 {
        self.load_settings()
            .ok()
            .and_then(|s| s["memory_retention_days"].as_u64())
            .unwrap_or(90) as u32
    }

    pub fn cron_scheduler_enabled(&self) -> bool {
        self.load_settings()
            .ok()
            .and_then(|s| s["cron_scheduler_enabled"].as_bool())
            .unwrap_or(false)
    }

    // ── Optional Cron Schedules (Stage 7) ───────────────────────────────────
    pub fn upsert_schedule(&mut self, input: CronScheduleInput) -> Result<CronSchedule, StorageError> {
        schedule::upsert_schedule_conn(&self.conn, input)
    }

    pub fn get_schedule(&self, schedule_id: &str) -> Result<CronSchedule, StorageError> {
        schedule::get_schedule_conn(&self.conn, schedule_id)
    }

    pub fn list_schedules(&self) -> Result<Vec<CronSchedule>, StorageError> {
        schedule::list_schedules_conn(&self.conn)
    }

    pub fn set_schedule_enabled(
        &mut self,
        schedule_id: &str,
        enabled: bool,
    ) -> Result<CronSchedule, StorageError> {
        schedule::set_schedule_enabled_conn(&self.conn, schedule_id, enabled)
    }

    pub fn delete_schedule(&mut self, schedule_id: &str) -> Result<bool, StorageError> {
        schedule::delete_schedule_conn(&self.conn, schedule_id)
    }

    pub fn list_due_schedules(&self, now: DateTime<Utc>) -> Result<Vec<CronSchedule>, StorageError> {
        schedule::list_due_schedules_conn(&self.conn, now)
    }

    pub fn mark_schedule_triggered(
        &mut self,
        schedule_id: &str,
        run_id: &str,
        now: DateTime<Utc>,
    ) -> Result<(), StorageError> {
        schedule::mark_schedule_triggered_conn(&self.conn, schedule_id, run_id, now)
    }
}

impl MemoryStore for Storage {
    fn upsert_memory(&mut self, mut input: MemoryInput) -> Result<MemoryRecord, StorageError> {
        if input.retention_days.is_none() {
            input.retention_days = Some(self.memory_retention_days());
        }
        memory::upsert_memory_conn(&self.conn, input)
    }

    fn list_memories(
        &self,
        scope: Option<&str>,
        scope_key: Option<&str>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, StorageError> {
        memory::list_memories_conn(&self.conn, scope, scope_key, kind, limit)
    }

    fn search_memories(
        &self,
        query: &str,
        scope: Option<&str>,
        scope_key: Option<&str>,
        kind: Option<&str>,
        query_embedding: Option<&[f32]>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, StorageError> {
        memory::search_memories_conn(
            &self.conn,
            query,
            scope,
            scope_key,
            kind,
            query_embedding,
            limit,
        )
    }

    fn recall_for_step(
        &mut self,
        repo: Option<&str>,
        bundle_id: Option<&str>,
        query_text: &str,
        query_embedding: Option<&[f32]>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, StorageError> {
        memory::recall_for_step_conn(
            &self.conn,
            repo,
            bundle_id,
            query_text,
            query_embedding,
            limit,
        )
    }

    fn set_memory_pinned(
        &mut self,
        memory_id: &str,
        pinned: bool,
    ) -> Result<MemoryRecord, StorageError> {
        memory::set_memory_pinned_conn(&self.conn, memory_id, pinned)
    }

    fn delete_memory(&mut self, memory_id: &str) -> Result<bool, StorageError> {
        memory::delete_memory_conn(&self.conn, memory_id)
    }

    fn prune_expired_memories(&mut self) -> Result<usize, StorageError> {
        memory::prune_expired_memories_conn(&self.conn)
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Derives a crisp 1-2 word task description from a Bundle Run's inputs for sidebar display.
/// Prefers an explicit `task_label`/`title`/`label` input; otherwise extracts the first 2
/// meaningful topic words from `question`/`requirements`/`task`/`prompt`.
fn summarize_run_task_short(inputs: &Value) -> Option<String> {
    let obj = inputs.as_object()?;
    for key in ["task_label", "title", "label"] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            let words: Vec<&str> = s.split_whitespace().take(3).collect();
            if !words.is_empty() {
                let joined = words.join(" ");
                return Some(joined.chars().take(20).collect());
            }
        }
    }
    let raw = ["question", "requirements", "task", "prompt", "backend_spec", "audit_question"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    const STOP: &[&str] = &[
        "a", "an", "the", "in", "of", "for", "to", "on", "and", "or", "is", "are", "was", "were",
        "be", "by", "at", "as", "it", "its", "this", "that", "these", "those", "with", "from",
        "about", "into", "over", "under", "how", "what", "why", "which", "where", "when", "who",
        "please", "can", "could", "should", "would", "do", "does", "did", "we", "you", "our", "my",
        "me", "all", "any", "explain", "describe", "investigate", "research", "check", "find",
        "list", "analyze", "compare", "review", "assess", "evaluate", "implement", "fix", "add",
        "create", "make", "build", "update", "write", "use", "using", "work", "works", "working",
        "including", "include", "quickly", "fast", "new", "current", "existing", "repo", "codebase",
    ];

    let cleaned: Vec<String> = raw
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_' && c != '/')
                .to_string()
        })
        .filter(|w| !w.is_empty() && !w.starts_with("http"))
        .collect();

    let mut picked: Vec<String> = cleaned
        .iter()
        .filter(|w| {
            let low = w.to_ascii_lowercase();
            low.len() >= 2 && !STOP.contains(&low.as_str())
        })
        .take(2)
        .cloned()
        .collect();

    if picked.is_empty() {
        picked = cleaned.into_iter().take(2).collect();
    }
    if picked.is_empty() {
        return None;
    }
    let joined = picked.join(" ");
    Some(joined.chars().take(20).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;
    use lattice_core::validate::SchemaRegistry;

    #[test]
    fn storage_lifecycle_outbox_fts_artifact_and_crash_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = SchemaRegistry::new();
        let yaml = include_str!("../../../documentation/reference/examples/coding.bundle.yaml");
        let doc = reg.validate_bundle_yaml(yaml).unwrap();

        let (run_id, seat_id);
        {
            let mut store = Storage::open(tmp.path()).unwrap();
            let sum = store.register_bundle(yaml, &doc).unwrap();
            assert_eq!(sum.bundle_id, "lattice.coding-pcr");
            assert!(matches!(
                store.register_bundle(yaml, &doc),
                Err(StorageError::VersionImmutable(_, _))
            ));

            let (rid, ver) = store
                .start_bundle_run("lattice.coding-pcr", Some("1.0.0"), &json!({"repo": "/r"}), None, None)
                .unwrap();
            assert_eq!(ver, "1.0.0");
            run_id = rid;
            seat_id = format!("{run_id}:coder");

            let graph = store.get_bundle_graph(&run_id).unwrap();
            assert_eq!(graph.nodes.len(), 3);
            assert_eq!(graph.cycle_guards.len(), 1);
            assert_eq!(graph.cycle_guards[0].max_iterations, 3);

            let inst_id = store
                .register_agent_instance(&seat_id, "codex", "secret_seat_tok_1")
                .unwrap();
            assert_eq!(
                store.verify_seat_token(&seat_id, "secret_seat_tok_1").unwrap(),
                Some(inst_id.clone())
            );
            assert_eq!(store.verify_seat_token(&seat_id, "wrong").unwrap(), None);

            store
                .append_transcript(
                    &run_id,
                    &seat_id,
                    Some(&inst_id),
                    "assistant",
                    "Verified durable outbox checkpoint recovery.",
                    &json!({}),
                )
                .unwrap();

            let art = store
                .write_artifact(&run_id, Some("plan"), "plan.md", "text/markdown", b"# Plan\n")
                .unwrap();
            assert_eq!(art.size_bytes, Some(7));
            assert!(tmp.path().join("runs").join(&run_id).join("artifacts/plan.md").exists());
        }

        // Simulate daemon restart against the same data_dir
        let store2 = Storage::open(tmp.path()).unwrap();
        assert!(store2.recover_unacked_outbox_count().unwrap() >= 1);
        let hits = store2.search_transcripts("checkpoint", Some(&run_id)).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn semantic_memory_hybrid_recall_dedup_pin_and_cron_schedules() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Storage::open(tmp.path()).unwrap();

        // Both Stage 7 modules are strictly opt-in OFF by default (AT-08 / CON-10)
        assert!(!store.cron_scheduler_enabled());
        assert!(!store.semantic_memory_enabled());

        // Add semantic, procedural, and episodic memories + cosine vector embeddings
        let m1 = store
            .upsert_memory(MemoryInput {
                scope: "repo".into(),
                scope_key: "/repos/ravix".into(),
                category: "semantic".into(),
                title: "Use pnpm workspace".into(),
                content: "Always run pnpm test instead of npm in the Ravix repo.".into(),
                tags: vec!["build".into(), "pnpm".into()],
                importance: Some(4),
                embedding: Some(vec![0.9, 0.1, 0.0]),
                ..Default::default()
            })
            .unwrap();
        let m2 = store
            .upsert_memory(MemoryInput {
                scope: "global".into(),
                category: "procedural".into(),
                title: "Concise summaries".into(),
                content: "Keep architectural summaries concise with exact file anchors.".into(),
                tags: vec!["style".into()],
                importance: Some(5),
                pinned: true,
                embedding: Some(vec![0.0, 0.9, 0.1]),
                ..Default::default()
            })
            .unwrap();

        // Deduplication updates in place when (scope, scope_key, title) matches (legacy alias 'convention' -> 'semantic')
        let m1_dup = store
            .upsert_memory(MemoryInput {
                scope: "repo".into(),
                scope_key: "/repos/ravix".into(),
                category: "convention".into(),
                title: "use pnpm workspace".into(),
                content: "Always run pnpm test --filter in Ravix.".into(),
                importance: Some(5),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(m1.memory_id, m1_dup.memory_id);
        assert_eq!(m1_dup.category, "semantic");
        assert_eq!(store.list_memories(None, None, None, 50).unwrap().len(), 2);
        assert_eq!(
            store
                .list_memories(None, None, Some("procedural"), 50)
                .unwrap()
                .len(),
            1
        );

        // Hybrid recall matches keyword + vector + scope boost
        let recalled = store
            .recall_for_step(
                Some("/repos/ravix"),
                None,
                "how to run pnpm tests",
                Some(&[0.95, 0.05, 0.0]),
                5,
            )
            .unwrap();
        assert!(!recalled.is_empty());
        assert_eq!(recalled[0].memory_id, m1.memory_id);

        // Pin/unpin + delete
        let unpinned = store.set_memory_pinned(&m2.memory_id, false).unwrap();
        assert!(!unpinned.pinned);
        assert!(store.delete_memory(&m2.memory_id).unwrap());

        // Cron parser & schedule CRUD
        let parsed = ParsedCron::parse("0 */6 * * *").unwrap();
        let next = parsed.next_after(Utc::now()).unwrap();
        assert_eq!(next.minute(), 0);
        assert!(ParsedCron::parse("bad cron").is_err());

        let sch = store
            .upsert_schedule(CronScheduleInput {
                schedule_id: None,
                name: "Nightly Hotwash".into(),
                bundle_id: "lattice.hotwash".into(),
                bundle_version: Some("1.0.0".into()),
                cron_expr: "0 2 * * *".into(),
                enabled: false,
                inputs: json!({ "window_hours": 24 }),
                harness_override: None,
            })
            .unwrap();
        assert!(!sch.enabled);
        let enabled = store.set_schedule_enabled(&sch.schedule_id, true).unwrap();
        assert!(enabled.enabled);
        assert_eq!(store.list_schedules().unwrap().len(), 1);
        assert!(store.delete_schedule(&sch.schedule_id).unwrap());
    }
}
