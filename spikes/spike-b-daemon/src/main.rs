use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use jsonschema::Validator;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

const SQLITE_V1_DDL: &str =
    include_str!("../../../documentation/reference/schemas/storage.v1.sqlite.sql");
const BUNDLE_SCHEMA_JSON: &str =
    include_str!("../../../documentation/reference/schemas/agent-bundle.v1.schema.json");
const SOCKET_SCHEMA_JSON: &str =
    include_str!("../../../documentation/reference/schemas/socket-message.v1.schema.json");
const CONFIG_SCHEMA_JSON: &str =
    include_str!("../../../documentation/reference/schemas/global-config.v1.schema.json");
const EVAL_SCHEMA_JSON: &str =
    include_str!("../../../documentation/reference/schemas/evaluation-policy.v1.schema.json");

const EXAMPLE_SINGLE_YAML: &str =
    include_str!("../../../documentation/reference/examples/single-agent.bundle.yaml");
const EXAMPLE_CODING_YAML: &str =
    include_str!("../../../documentation/reference/examples/coding.bundle.yaml");
const EXAMPLE_PARALLEL_YAML: &str =
    include_str!("../../../documentation/reference/examples/parallel-coding.bundle.yaml");
const EXAMPLE_CONFIG_YAML: &str =
    include_str!("../../../documentation/reference/examples/config.v1.yaml");
const EXAMPLE_EVAL_YAML: &str =
    include_str!("../../../documentation/reference/examples/evaluation-policy.v1.yaml");

fn parse_yaml_1_2(src: &str) -> Result<Value, String> {
    let mut opts = serde_saphyr::Options::default();
    opts.strict_booleans = true;
    serde_saphyr::from_str_with_options(src, opts).map_err(|e| e.to_string())
}

fn sha256_hex(input: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(input);
    hex::encode(h.finalize())
}

// ============================================================================
// Stage 1 + Stage 2 Agent Bundle Validator (YAML 1.2 + Draft 2020-12 + Graph)
// ============================================================================
struct BundleValidator {
    schema: Validator,
}

impl BundleValidator {
    fn new() -> Self {
        let schema_val: Value =
            serde_json::from_str(BUNDLE_SCHEMA_JSON).expect("valid bundle JSON Schema");
        let schema = jsonschema::draft202012::new(&schema_val).expect("compile Draft 2020-12");
        Self { schema }
    }

    fn validate_yaml(&self, yaml_src: &str) -> Result<Value, Vec<String>> {
        let doc: Value =
            parse_yaml_1_2(yaml_src).map_err(|e| vec![format!("VAL-01 YAML parse error: {e}")])?;
        self.validate_value(&doc)?;
        Ok(doc)
    }

    fn validate_value(&self, doc: &Value) -> Result<(), Vec<String>> {
        let mut errors: Vec<String> = self
            .schema
            .iter_errors(doc)
            .map(|e| format!("VAL-01 schema error at {}: {}", e.instance_path(), e))
            .collect();
        if !errors.is_empty() {
            return Err(errors);
        }

        // Stage 2: Reference integrity, reachability, cycle guards, parallel seat uniqueness
        let roles: HashSet<&str> = doc
            .get("roles")
            .and_then(|v| v.as_object())
            .map(|m| m.keys().map(String::as_str).collect())
            .unwrap_or_default();
        let entry = doc["graph"]["entry"].as_str().unwrap_or("");
        let steps = doc["graph"]["steps"].as_object().expect("steps object");
        let terminals: HashSet<&str> = HashSet::from(["$complete", "$fail", "$escalate"]);

        if !steps.contains_key(entry) {
            errors.push(format!("VAL-02: entry '{entry}' missing from graph.steps"));
        }

        // Adjacency: step -> Vec<(target, guarded, on_exhausted)>
        let mut adj: HashMap<&str, Vec<(&str, bool, Option<&str>)>> = HashMap::new();
        for (sid, step) in steps {
            let kind = step["kind"].as_str().unwrap_or("");
            match kind {
                "agent" => {
                    let role = step["role"].as_str().unwrap_or("");
                    if !roles.contains(role) {
                        errors.push(format!("VAL-02: step '{sid}' unknown role '{role}'"));
                    }
                }
                "parallel" => {
                    let mut seats = HashSet::new();
                    if let Some(branches) = step["branches"].as_object() {
                        for (bid, br) in branches {
                            if br["kind"].as_str() == Some("agent") {
                                let role = br["role"].as_str().unwrap_or("");
                                if !roles.contains(role) {
                                    errors.push(format!(
                                        "VAL-02: parallel '{sid}.{bid}' unknown role '{role}'"
                                    ));
                                }
                                let seat = br
                                    .get("seat")
                                    .and_then(|v| v.as_str())
                                    .map(String::from)
                                    .unwrap_or_else(|| format!("{sid}.{bid}"));
                                if !seats.insert(seat.clone()) {
                                    errors.push(format!(
                                        "VAL-05: duplicate parallel seat '{seat}' in '{sid}'"
                                    ));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }

            let entry_adj = adj.entry(sid.as_str()).or_default();
            if let Some(trans) = step["transitions"].as_object() {
                for (edge_name, edge) in trans {
                    let (target, guarded, on_ex) = if let Some(s) = edge.as_str() {
                        (s, false, None)
                    } else {
                        let t = edge["target"].as_str().unwrap_or("");
                        let max_it = edge["max_iterations"].as_u64().unwrap_or(0);
                        let ox = edge["on_exhausted"].as_str();
                        (t, max_it >= 1, ox)
                    };
                    if !terminals.contains(target) && !steps.contains_key(target) {
                        errors.push(format!(
                            "VAL-02: '{sid}.{edge_name}' targets unknown '{target}'"
                        ));
                    }
                    if let Some(ox) = on_ex {
                        if !terminals.contains(ox) && !steps.contains_key(ox) {
                            errors.push(format!(
                                "VAL-02: '{sid}.{edge_name}.on_exhausted' unknown '{ox}'"
                            ));
                        }
                    }
                    entry_adj.push((target, guarded, on_ex));
                }
            }
        }

        // VAL-03: Reachability + path to $complete
        let mut visited: HashSet<&str> = HashSet::new();
        let mut stack = Vec::new();
        if steps.contains_key(entry) {
            stack.push(entry);
        }
        let mut reaches_complete = false;
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            if let Some(edges) = adj.get(cur) {
                for &(tgt, _, on_ex) in edges {
                    if tgt == "$complete" || on_ex == Some("$complete") {
                        reaches_complete = true;
                    }
                    if steps.contains_key(tgt) && !visited.contains(tgt) {
                        stack.push(tgt);
                    }
                    if let Some(ox) = on_ex {
                        if steps.contains_key(ox) && !visited.contains(ox) {
                            stack.push(ox);
                        }
                    }
                }
            }
        }
        for sid in steps.keys() {
            if !visited.contains(sid.as_str()) {
                errors.push(format!("VAL-03: unreachable step '{sid}'"));
            }
        }
        if !reaches_complete {
            errors.push("VAL-03: no path reaches $complete".to_string());
        }

        // VAL-04: Mandatory cycle guards
        fn dfs<'a>(
            u: &'a str,
            steps: &serde_json::Map<String, Value>,
            adj: &HashMap<&'a str, Vec<(&'a str, bool, Option<&'a str>)>>,
            path: &mut Vec<&'a str>,
            edge_guards: &mut Vec<(bool, Option<&'a str>)>,
            errors: &mut Vec<String>,
        ) {
            if let Some(edges) = adj.get(u) {
                for &(tgt, guarded, on_ex) in edges {
                    if !steps.contains_key(tgt) {
                        continue;
                    }
                    if let Some(idx) = path.iter().position(|&n| n == tgt) {
                        let cycle_nodes: HashSet<&str> = path[idx..].iter().copied().collect();
                        let mut has_guard =
                            guarded && on_ex.map(|ox| !cycle_nodes.contains(ox)).unwrap_or(false);
                        for &(g, ox) in &edge_guards[idx..] {
                            if g && ox.map(|o| !cycle_nodes.contains(o)).unwrap_or(false) {
                                has_guard = true;
                            }
                        }
                        if !has_guard {
                            errors.push(format!(
                                "VAL-04: unguarded cycle detected involving '{tgt}'"
                            ));
                        }
                    } else {
                        path.push(tgt);
                        edge_guards.push((guarded, on_ex));
                        dfs(tgt, steps, adj, path, edge_guards, errors);
                        edge_guards.pop();
                        path.pop();
                    }
                }
            }
        }

        if steps.contains_key(entry) {
            let mut path = vec![entry];
            let mut edge_guards = Vec::new();
            dfs(entry, steps, &adj, &mut path, &mut edge_guards, &mut errors);
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

// ============================================================================
// Durable SQLite WAL + Outbox + FTS5 Store (ADR-0014)
// ============================================================================
struct Store {
    conn: Connection,
}

impl Store {
    fn open(db_path: &Path, backup_dir: &Path) -> Self {
        let existed = db_path.exists();
        let conn = Connection::open(db_path).expect("open sqlite db");
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;",
        )
        .expect("set pragmas");

        // Check migration ledger & take pre-migration VACUUM INTO backup if upgrading
        let applied: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_migrations'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let needs_v1 = if applied == 0 {
            true
        } else {
            conn.query_row(
                "SELECT version FROM schema_migrations WHERE version = 1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .expect("query migration")
            .is_none()
        };

        if needs_v1 {
            if existed {
                fs::create_dir_all(backup_dir).expect("create backup dir");
                let backup_file = backup_dir.join("lattice-pre-v1.db");
                let _ = fs::remove_file(&backup_file);
                conn.execute(
                    &format!("VACUUM INTO '{}'", backup_file.display()),
                    [],
                )
                .expect("pre-migration VACUUM INTO");
            }
            conn.execute_batch(SQLITE_V1_DDL).expect("apply storage.v1.sqlite.sql");
            conn.execute(
                "INSERT OR IGNORE INTO schema_migrations (version, name, checksum_sha256, applied_at) VALUES (1, '0001_initial', ?1, '2026-12-10T18:40:00Z')",
                params![sha256_hex(SQLITE_V1_DDL.as_bytes())],
            )
            .expect("record migration");
        }

        // Verify pragmas
        let jm: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0)).unwrap();
        let sync_mode: i64 = conn.pragma_query_value(None, "synchronous", |r| r.get(0)).unwrap();
        let fk: i64 = conn.pragma_query_value(None, "foreign_keys", |r| r.get(0)).unwrap();
        assert_eq!(jm.to_lowercase(), "wal");
        assert_eq!(sync_mode, 2, "expected synchronous=FULL (2)");
        assert_eq!(fk, 1, "expected foreign_keys=ON (1)");

        Self { conn }
    }

    fn backup_now(&self, backup_file: &Path) {
        if let Some(parent) = backup_file.parent() {
            fs::create_dir_all(parent).expect("create backup dir");
        }
        let _ = fs::remove_file(backup_file);
        self.conn
            .execute(&format!("VACUUM INTO '{}'", backup_file.display()), [])
            .expect("VACUUM INTO backup");
        fs::set_permissions(backup_file, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }

    fn register_bundle(&mut self, yaml_src: &str, doc: &Value) -> Result<(String, String), String> {
        let id = doc["metadata"]["id"].as_str().unwrap().to_string();
        let version = doc["metadata"]["version"].as_str().unwrap().to_string();
        let name = doc["metadata"]["name"].as_str().unwrap();
        let desc = doc["metadata"]["description"].as_str().unwrap();
        let crit = doc["discovery"]["invocation_criteria"].as_str().unwrap();
        let tags = serde_json::to_string(doc.get("tags").unwrap_or(&json!([]))).unwrap();
        let canonical = serde_json::to_string(doc).unwrap();
        let digest = sha256_hex(canonical.as_bytes());
        let ts = "2026-12-10T18:40:00Z";
        self.conn
            .execute(
                "INSERT INTO agent_bundles (bundle_id, version, name, description, invocation_criteria, tags_json, source_yaml, canonical_json, content_sha256, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![id, version, name, desc, crit, tags, yaml_src, canonical, digest, ts],
            )
            .map_err(|e| format!("VERSION_IMMUTABLE or insert error: {e}"))?;
        Ok((id, version))
    }

    fn start_run_with_outbox(
        &mut self,
        run_id: &str,
        bundle_id: &str,
        version: &str,
        seat_id: &str,
        instance_id: &str,
        seat_token: &str,
        msg_id: &str,
    ) {
        let ts = "2026-12-10T18:40:01Z";
        let token_hash = sha256_hex(seat_token.as_bytes());
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("begin immediate");
        tx.execute(
            "INSERT INTO bundle_runs (run_id, bundle_id, bundle_version, status, inputs_json, created_at, started_at, updated_at)
             VALUES (?1,?2,?3,'running','{}',?4,?4,?4)",
            params![run_id, bundle_id, version, ts],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO seats (seat_id, run_id, role, current_instance_id, current_harness, status, created_at, updated_at)
             VALUES (?1,?2,'coder',?3,'codex','running',?4,?4)",
            params![seat_id, run_id, instance_id, ts],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO agent_instances (instance_id, seat_id, harness, seat_token_sha256, status, started_at)
             VALUES (?1,?2,'codex',?3,'running',?4)",
            params![instance_id, seat_id, token_hash, ts],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO step_executions (run_id, step_id, branch_id, kind, status, seat_id, attempt_count, started_at, updated_at)
             VALUES (?1,'implement','','agent','running',?2,1,?3,?3)",
            params![run_id, seat_id, ts],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO step_cycle_counters (run_id, source_step_id, trigger, target_step_id, iterations, max_iterations, on_exhausted, updated_at)
             VALUES (?1,'review','on_reject','implement',0,3,'$escalate',?2)",
            params![run_id, ts],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO checkpoints (checkpoint_id, run_id, seq, current_step_id, run_status, state_json, created_at)
             VALUES (?1,?2,1,'implement','running','{\"step\":\"implement\"}',?3)",
            params![format!("chk_{run_id}_1"), run_id, ts],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO durable_messages (message_id, run_id, correlation_id, source_seat_id, destination_seat_id, type, delivery_status, parts_json, artifacts_json, created_at)
             VALUES (?1,?2,'corr_01','$runtime',?3,'delegation','queued','[{\"kind\":\"text\",\"text\":\"Implement step\"}]','[]',?4)",
            params![msg_id, run_id, seat_id, ts],
        )
        .unwrap();
        tx.commit().expect("atomic tx commit");
    }

    fn verify_seat_token(&self, seat_id: &str, raw_token: &str) -> bool {
        let expected_hash = sha256_hex(raw_token.as_bytes());
        let found: Option<String> = self
            .conn
            .query_row(
                "SELECT instance_id FROM agent_instances
                 WHERE seat_id = ?1 AND seat_token_sha256 = ?2 AND token_revoked_at IS NULL AND status = 'running'",
                params![seat_id, expected_hash],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        found.is_some()
    }

    fn record_message_idempotent(&mut self, msg_id: &str, run_id: &str, src: &str, dst: &str, msg_type: &str, text: &str) -> bool {
        let ts = "2026-12-10T18:40:02Z";
        let parts = json!([{"kind": "text", "text": text}]).to_string();
        let inserted = self
            .conn
            .execute(
                "INSERT OR IGNORE INTO durable_messages (message_id, run_id, correlation_id, source_seat_id, destination_seat_id, type, delivery_status, parts_json, artifacts_json, created_at)
                 VALUES (?1,?2,'corr_01',?3,?4,?5,'queued',?6,'[]',?7)",
                params![msg_id, run_id, src, dst, msg_type, parts, ts],
            )
            .unwrap();
        inserted == 0 // true => already_recorded (deduplicated)
    }

    fn append_transcript(&mut self, run_id: &str, seat_id: &str, instance_id: &str, seq: i64, text: &str) {
        let ts = "2026-12-10T18:40:03Z";
        self.conn
            .execute(
                "INSERT INTO transcript_entries (run_id, seat_id, instance_id, seq, role, content_text, structured_json, created_at)
                 VALUES (?1,?2,?3,?4,'assistant',?5,'{}',?6)",
                params![run_id, seat_id, instance_id, seq, text, ts],
            )
            .unwrap();
    }

    fn fts_search(&self, query: &str) -> Vec<(String, String)> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT te.seat_id, te.content_text
                 FROM transcript_entries_fts f
                 JOIN transcript_entries te ON te.entry_id = f.rowid
                 WHERE transcript_entries_fts MATCH ?1",
            )
            .unwrap();
        stmt.query_map(params![query], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn recover_unacked_messages(&self) -> Vec<(String, String, String)> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT message_id, destination_seat_id, type FROM durable_messages WHERE acked_at IS NULL ORDER BY created_at",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }
}

// ============================================================================
// Minimal control.sock JSON-RPC 2.0 Server w/ SO_PEERCRED + Role Auth (ADR-0013)
// ============================================================================
#[derive(Clone)]
struct DaemonState {
    control_token: String,
    store: Arc<Mutex<Store>>,
    validator: Arc<BundleValidator>,
}

enum AuthRole {
    Unauthenticated,
    TuiOrCli,
    Adapter { seat_id: String },
}

async fn handle_client(stream: UnixStream, state: DaemonState) {
    // Layer 2: OS kernel peer-credential UID verification (SO_PEERCRED on Linux)
    let peer = stream.peer_cred().expect("SO_PEERCRED");
    let expected_uid = unsafe { libc::geteuid() };
    if peer.uid() != expected_uid {
        return; // Immediate disconnect on UID mismatch
    }

    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    let mut role = AuthRole::Unauthenticated;

    while let Ok(Some(line)) = lines.next_line().await {
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                let err = json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}});
                let _ = write_half.write_all(format!("{err}\n").as_bytes()).await;
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let resp = match (&role, method) {
            (AuthRole::Unauthenticated, "auth.hello") => {
                let req_role = params.get("role").and_then(|v| v.as_str()).unwrap_or("");
                match req_role {
                    "tui" | "cli" => {
                        let tok = params.get("control_token").and_then(|v| v.as_str()).unwrap_or("");
                        if tok == state.control_token {
                            role = AuthRole::TuiOrCli;
                            json!({"jsonrpc":"2.0","id":id,"result":{"authenticated":true,"role":req_role,"peer_uid":peer.uid()}})
                        } else {
                            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"UNAUTHENTICATED"}})
                        }
                    }
                    "adapter" => {
                        let sid = params.get("seat_id").and_then(|v| v.as_str()).unwrap_or("");
                        let tok = params.get("seat_token").and_then(|v| v.as_str()).unwrap_or("");
                        let ok = state.store.lock().unwrap().verify_seat_token(sid, tok);
                        if ok {
                            role = AuthRole::Adapter { seat_id: sid.to_string() };
                            json!({"jsonrpc":"2.0","id":id,"result":{"authenticated":true,"role":"adapter","scoped_seat_id":sid}})
                        } else {
                            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"UNAUTHENTICATED"}})
                        }
                    }
                    _ => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"Invalid role"}}),
                }
            }
            (AuthRole::Unauthenticated, _) => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"UNAUTHENTICATED"}})
            }
            (AuthRole::TuiOrCli, "registry.register") => {
                let yaml_src = params.get("yaml").and_then(|v| v.as_str()).unwrap_or("");
                match state.validator.validate_yaml(yaml_src) {
                    Ok(doc) => match state.store.lock().unwrap().register_bundle(yaml_src, &doc) {
                        Ok((bid, ver)) => json!({"jsonrpc":"2.0","id":id,"result":{"bundle_id":bid,"version":ver}}),
                        Err(e) => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32011,"message":e}}),
                    },
                    Err(errs) => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32010,"message":"BUNDLE_VALIDATION_FAILED","data":errs}}),
                }
            }
            (AuthRole::TuiOrCli, "bundle.start") => {
                let run_id = params["run_id"].as_str().unwrap_or("run_01");
                let bid = params["bundle_id"].as_str().unwrap_or("");
                let ver = params["version"].as_str().unwrap_or("");
                let sid = params["seat_id"].as_str().unwrap_or("run_01:coder");
                let iid = params["instance_id"].as_str().unwrap_or("inst_01");
                let stok = params["seat_token"].as_str().unwrap_or("st_secret_01");
                let mid = params["msg_id"].as_str().unwrap_or("msg_delegation_01");
                state.store.lock().unwrap().start_run_with_outbox(run_id, bid, ver, sid, iid, stok, mid);
                json!({"jsonrpc":"2.0","id":id,"result":{"run_id":run_id,"pinned_version":ver}})
            }
            (AuthRole::TuiOrCli, "bundle.graph.get") => {
                let run_id = params["run_id"].as_str().unwrap_or("run_01");
                let s = state.store.lock().unwrap();
                let status: String = s
                    .conn
                    .query_row("SELECT status FROM step_executions WHERE run_id=?1 AND step_id='implement'", params![run_id], |r| r.get(0))
                    .unwrap();
                let (iters, max_it): (i64, i64) = s
                    .conn
                    .query_row("SELECT iterations, max_iterations FROM step_cycle_counters WHERE run_id=?1", params![run_id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap();
                json!({"jsonrpc":"2.0","id":id,"result":{"run_id":run_id,"nodes":[{"step_id":"implement","status":status}],"cycle_guards":[{"edge":"review->implement","iterations":iters,"max_iterations":max_it}]}})
            }
            (AuthRole::TuiOrCli, "seat.transcript.query") => {
                let q = params["query"].as_str().unwrap_or("");
                let hits = state.store.lock().unwrap().fts_search(q);
                json!({"jsonrpc":"2.0","id":id,"result":{"hits":hits}})
            }
            (AuthRole::TuiOrCli, "system.ping") => {
                json!({"jsonrpc":"2.0","id":id,"result":{"ok":true,"protocol_version":"lattice.ipc/v1"}})
            }
            // Adapter scope enforcement (ADR-0013): strictly bound to own seat_id
            (AuthRole::Adapter { seat_id }, "adapter.hook.event") => {
                let target_seat = params.get("seat_id").and_then(|v| v.as_str()).unwrap_or("");
                if target_seat != seat_id {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32002,"message":"FORBIDDEN_SCOPE: adapter cannot emit events for another seat"}})
                } else {
                    json!({"jsonrpc":"2.0","id":id,"result":{"accepted":true,"seat_id":seat_id}})
                }
            }
            (AuthRole::Adapter { seat_id }, "adapter.transcript.append") => {
                let run_id = params["run_id"].as_str().unwrap_or("run_01");
                let iid = params["instance_id"].as_str().unwrap_or("inst_01");
                let seq = params["seq"].as_i64().unwrap_or(1);
                let text = params["content_text"].as_str().unwrap_or("");
                state.store.lock().unwrap().append_transcript(run_id, seat_id, iid, seq, text);
                json!({"jsonrpc":"2.0","id":id,"result":{"recorded":true}})
            }
            (AuthRole::Adapter { seat_id }, "mailbox.send") => {
                let mid = params["message_id"].as_str().unwrap_or("msg_clarify_01");
                let run_id = params["run_id"].as_str().unwrap_or("run_01");
                let dup = state.store.lock().unwrap().record_message_idempotent(
                    mid,
                    run_id,
                    seat_id,
                    &format!("$coordinator:{run_id}"),
                    "clarification",
                    "Need clarification on edge case.",
                );
                json!({"jsonrpc":"2.0","id":id,"result":{"message_id":mid,"already_recorded":dup}})
            }
            (AuthRole::Adapter { .. }, _) => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32002,"message":"FORBIDDEN_SCOPE: adapter role cannot invoke control RPC"}})
            }
            _ => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
        };

        let _ = write_half.write_all(format!("{resp}\n").as_bytes()).await;
    }
}

async fn rpc_call(stream: &mut UnixStream, req: Value) -> Value {
    let mut line = serde_json::to_string(&req).unwrap();
    line.push('\n');
    stream.write_all(line.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).await.unwrap();
    serde_json::from_str(&resp_line).unwrap()
}

fn spawn_daemon(sock_path: PathBuf, state: DaemonState) -> tokio::task::JoinHandle<()> {
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind control.sock");
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = state.clone();
            tokio::spawn(async move { handle_client(stream, st).await });
        }
    })
}

#[tokio::main]
async fn main() {
    println!("=== Lattice Spike B: Rust Daemon Foundation Validation (ADR-0008/0010/0012/0013/0014) ===\n");

    // 1. Validate ALL 5 checked-in JSON Schemas + YAML 1.2 examples in Rust!
    let bv = BundleValidator::new();
    for (name, src) in [
        ("single-agent.bundle.yaml", EXAMPLE_SINGLE_YAML),
        ("coding.bundle.yaml", EXAMPLE_CODING_YAML),
        ("parallel-coding.bundle.yaml", EXAMPLE_PARALLEL_YAML),
    ] {
        bv.validate_yaml(src)
            .unwrap_or_else(|e| panic!("{name} failed Rust Stage 1+2 validation: {e:?}"));
    }
    // Confirm YAML 1.2 Core Schema: unquoted 'yes'/'no' remain strings (no YAML 1.1 boolean coercion)
    let y12: Value = parse_yaml_1_2("flag_word: yes\noff_word: no\nbool_val: true\n").unwrap();
    assert_eq!(y12["flag_word"], Value::String("yes".into()));
    assert_eq!(y12["off_word"], Value::String("no".into()));
    assert_eq!(y12["bool_val"], Value::Bool(true));

    // Confirm Config + Evaluation schemas compile & validate examples in Rust
    let cfg_schema = jsonschema::draft202012::new(&serde_json::from_str(CONFIG_SCHEMA_JSON).unwrap()).unwrap();
    let cfg_val: Value = parse_yaml_1_2(EXAMPLE_CONFIG_YAML).unwrap();
    assert!(cfg_schema.is_valid(&cfg_val), "config.v1.yaml must pass Rust Draft 2020-12");

    let eval_schema = jsonschema::draft202012::new(&serde_json::from_str(EVAL_SCHEMA_JSON).unwrap()).unwrap();
    let eval_val: Value = parse_yaml_1_2(EXAMPLE_EVAL_YAML).unwrap();
    assert!(eval_schema.is_valid(&eval_val), "evaluation-policy.v1.yaml must pass Rust Draft 2020-12");

    let _sock_schema = jsonschema::draft202012::new(&serde_json::from_str(SOCKET_SCHEMA_JSON).unwrap()).unwrap();

    // Negative test: unguarded review -> implement cycle rejected by Rust Stage 2 VAL-04
    let mut bad_cycle: Value = parse_yaml_1_2(EXAMPLE_CODING_YAML).unwrap();
    bad_cycle["graph"]["steps"]["review"]["transitions"]["on_reject"] = json!("implement");
    let cyc_errs = bv.validate_value(&bad_cycle).unwrap_err();
    assert!(cyc_errs.iter().any(|e| e.contains("VAL-04")), "expected VAL-04 error, got {cyc_errs:?}");
    println!("1. PASS: Rust YAML 1.2 (serde-saphyr 3.0) + Draft 2020-12 (jsonschema 0.65) + Stage 2 VAL-01..05 validated all examples & rejected unguarded cycle.");

    // 2. Setup 0700 runtime/data directories + SQLite WAL/FTS5 store + daemon socket
    let tmp = tempfile::tempdir().unwrap();
    let runtime_dir = tmp.path().join("run");
    let state_dir = tmp.path().join("state");
    let backup_dir = state_dir.join("backups");
    fs::create_dir_all(&runtime_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = runtime_dir.join("control.sock");
    let db_path = state_dir.join("lattice.db");

    let store = Arc::new(Mutex::new(Store::open(&db_path, &backup_dir)));
    let control_token = "ctrl_tok_9f8e7d6c5b4a3210".to_string();
    let seat_token = "st_ephemeral_coder_xyz987".to_string();

    let state = DaemonState {
        control_token: control_token.clone(),
        store: store.clone(),
        validator: Arc::new(bv),
    };
    let server_handle = spawn_daemon(sock_path.clone(), state.clone());
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    // 3. Test unauthenticated rejection, TUI auth + register + start + graph.get
    let mut tui = UnixStream::connect(&sock_path).await.unwrap();
    let unauth = rpc_call(&mut tui, json!({"jsonrpc":"2.0","id":1,"method":"system.ping"})).await;
    assert_eq!(unauth["error"]["code"], -32001);

    let hello = rpc_call(&mut tui, json!({
        "jsonrpc":"2.0","id":2,"method":"auth.hello",
        "params":{"role":"tui","control_token":control_token}
    })).await;
    assert_eq!(hello["result"]["authenticated"], true);

    let reg = rpc_call(&mut tui, json!({
        "jsonrpc":"2.0","id":3,"method":"registry.register",
        "params":{"yaml":EXAMPLE_CODING_YAML}
    })).await;
    assert_eq!(reg["result"]["bundle_id"], "lattice.coding-pcr");

    let started = rpc_call(&mut tui, json!({
        "jsonrpc":"2.0","id":4,"method":"bundle.start",
        "params":{
            "run_id":"run_01","bundle_id":"lattice.coding-pcr","version":"1.0.0",
            "seat_id":"run_01:coder","instance_id":"inst_01","seat_token":seat_token,
            "msg_id":"msg_delegation_01"
        }
    })).await;
    assert_eq!(started["result"]["pinned_version"], "1.0.0");

    let graph = rpc_call(&mut tui, json!({
        "jsonrpc":"2.0","id":5,"method":"bundle.graph.get","params":{"run_id":"run_01"}
    })).await;
    assert_eq!(graph["result"]["nodes"][0]["status"], "running");
    println!("2. PASS: control.sock (0700/0600) + SO_PEERCRED UID + auth.hello + registry.register + bundle.start + bundle.graph.get.");

    // 4. Test Adapter Seat-scoped token auth + negative privilege escalation tests (ADR-0013)
    let mut adapter = UnixStream::connect(&sock_path).await.unwrap();
    let a_hello = rpc_call(&mut adapter, json!({
        "jsonrpc":"2.0","id":10,"method":"auth.hello",
        "params":{"role":"adapter","seat_id":"run_01:coder","seat_token":seat_token}
    })).await;
    assert_eq!(a_hello["result"]["scoped_seat_id"], "run_01:coder");

    // Negative 1: adapter cannot call TUI/CLI bundle.start
    let forbid_ctrl = rpc_call(&mut adapter, json!({"jsonrpc":"2.0","id":11,"method":"bundle.start","params":{}})).await;
    assert_eq!(forbid_ctrl["error"]["code"], -32002);

    // Negative 2: adapter for coder cannot forge hook event for reviewer seat
    let forbid_other = rpc_call(&mut adapter, json!({
        "jsonrpc":"2.0","id":12,"method":"adapter.hook.event",
        "params":{"seat_id":"run_01:reviewer","event":"completed"}
    })).await;
    assert_eq!(forbid_other["error"]["code"], -32002);

    // Positive: adapter appends transcript & sends durable clarification (then tests idempotent dedup)
    let tr_ok = rpc_call(&mut adapter, json!({
        "jsonrpc":"2.0","id":13,"method":"adapter.transcript.append",
        "params":{"run_id":"run_01","instance_id":"inst_01","seq":1,"content_text":"Implemented WAL outbox deduplication successfully."}
    })).await;
    assert_eq!(tr_ok["result"]["recorded"], true);

    let msg1 = rpc_call(&mut adapter, json!({
        "jsonrpc":"2.0","id":14,"method":"mailbox.send",
        "params":{"message_id":"msg_clarify_01","run_id":"run_01"}
    })).await;
    assert_eq!(msg1["result"]["already_recorded"], false);

    let msg1_dup = rpc_call(&mut adapter, json!({
        "jsonrpc":"2.0","id":15,"method":"mailbox.send",
        "params":{"message_id":"msg_clarify_01","run_id":"run_01"}
    })).await;
    assert_eq!(msg1_dup["result"]["already_recorded"], true);
    println!("3. PASS: Adapter seat_token (SHA-256 hashed in DB) enforced strict Seat isolation (2 negative FORBIDDEN_SCOPE tests passed) + idempotent message_id dedup.");

    // 5. Measure JSON-RPC round-trip latency over control.sock (200 pings)
    let mut rpc_lat = Vec::with_capacity(200);
    for i in 0..200 {
        let t0 = Instant::now();
        let r = rpc_call(&mut tui, json!({"jsonrpc":"2.0","id":100+i,"method":"system.ping"})).await;
        assert_eq!(r["result"]["ok"], true);
        rpc_lat.push(t0.elapsed().as_micros());
    }
    rpc_lat.sort_unstable();
    let rpc_p50 = rpc_lat[rpc_lat.len() / 2];
    let rpc_p95 = rpc_lat[(rpc_lat.len() * 95) / 100];

    // 6. Measure synchronous=FULL atomic outbox writes (100 commits) + VACUUM INTO backup
    let t0 = Instant::now();
    {
        let mut s = store.lock().unwrap();
        for i in 0..100 {
            s.record_message_idempotent(
                &format!("msg_bench_{i:04}"),
                "run_01",
                "run_01:coder",
                "$runtime",
                "progress",
                "checkpoint bench",
            );
        }
        s.backup_now(&backup_dir.join("lattice-manual-backup.db"));
    }
    let full_sync_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(backup_dir.join("lattice-manual-backup.db").exists());

    // 7. Simulated Crash & Full Restart Reconciliation (AT-03)
    drop(tui);
    drop(adapter);
    server_handle.abort();
    drop(state);
    drop(store);

    // Fresh daemon startup against existing lattice.db
    let recovered_store = Store::open(&db_path, &backup_dir);
    let unacked = recovered_store.recover_unacked_messages();
    assert!(unacked.iter().any(|(id, _, _)| id == "msg_delegation_01"));
    assert!(unacked.iter().any(|(id, _, _)| id == "msg_clarify_01"));
    let fts_hits = recovered_store.fts_search("deduplication");
    assert_eq!(fts_hits.len(), 1);
    assert_eq!(fts_hits[0].0, "run_01:coder");
    println!(
        "4. PASS: Simulated crash & daemon restart recovered {} unacked outbox messages + FTS5 keyword search hit across restart.",
        unacked.len()
    );

    println!("\n--- Spike B Performance Summary ---");
    println!("control.sock JSON-RPC 2.0 ping (200 turns) : p50={rpc_p50} us | p95={rpc_p95} us");
    println!(
        "SQLite WAL synchronous=FULL (100 durable tx): {:.2} ms ({:.2} ms/tx, {:.0} tx/sec)",
        full_sync_ms,
        full_sync_ms / 100.0,
        100.0 / (full_sync_ms / 1000.0)
    );
    println!("\n=== Spike B complete ===");
}
