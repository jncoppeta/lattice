//! Pure-Rust daemon-native Live Task DAG engine (`lattice.dag/v1`).
//!
//! Eliminates `bus.sock` vs `control.sock` split-brain for `dag.create`, `dag.set`,
//! `dag.batch`, `dag.status`, `dag.list`, and `dag.reset`. Persists atomically under
//! `<data_dir>/dags/` with an in-memory cache for sub-millisecond transitions.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagArtifact {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha256: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<Value>,
    pub attached_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagNode {
    pub id: String,
    pub title: String,
    pub status: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub started_at_ms: Option<i64>,
    #[serde(default)]
    pub finished_at_ms: Option<i64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<DagArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveDag {
    pub version: String,
    pub dag_id: String,
    pub name: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub seat_id: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub nodes: Vec<DagNode>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn dag_cache() -> &'static Mutex<HashMap<PathBuf, HashMap<String, LiveDag>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, HashMap<String, LiveDag>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn dags_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("dags")
}

fn load_all_into_cache(data_dir: &Path) -> HashMap<String, LiveDag> {
    let dir = dags_dir(data_dir);
    let mut map = HashMap::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("json")
                && let Ok(text) = fs::read_to_string(&p)
                && let Ok(dag) = serde_json::from_str::<LiveDag>(&text)
            {
                map.insert(dag.dag_id.clone(), dag);
            }
        }
    }
    map
}

fn with_dags_mut<R>(
    data_dir: &Path,
    f: impl FnOnce(&mut HashMap<String, LiveDag>) -> R,
) -> R {
    let key = data_dir.to_path_buf();
    let mut outer = dag_cache().lock().unwrap();
    let map = outer
        .entry(key)
        .or_insert_with(|| load_all_into_cache(data_dir));
    f(map)
}

fn mirror_per_pane_dag_v1(data_dir: &Path, dag: &LiveDag) {
    let raw_seat = dag.seat_id.trim();
    if raw_seat.is_empty() {
        return;
    }
    let safe_seat: String = raw_seat
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
        .take(64)
        .collect();
    if safe_seat.is_empty() {
        return;
    }
    let dir = dags_dir(data_dir);
    let _ = lattice_core::platform::ensure_private_dir(&dir);
    let nodes_v1: Vec<Value> = dag
        .nodes
        .iter()
        .map(|n| {
            json!({
                "id": n.id,
                "title": n.title,
                "deps": n.depends_on,
                "state": n.status,
                "owner": n.owner,
                "result": n.note,
                "attempt": n.attempts.max(1),
                "duration_ms": n.duration_ms,
                "artifacts": n.artifacts,
            })
        })
        .collect();
    let v1_doc = json!({
        "schema": "lattice.dag/v1",
        "dag_id": dag.dag_id,
        "seat_id": raw_seat,
        "target": raw_seat,
        "title": dag.name,
        "workspace": dag.workspace,
        "updated_at_ms": dag.updated_at_ms,
        "nodes": nodes_v1,
    });
    if let Ok(bytes) = serde_json::to_vec_pretty(&v1_doc) {
        let _ = lattice_core::platform::write_private_atomic(
            &dir.join(format!("{safe_seat}.dag.json")),
            &bytes,
        );
    }
}

/// Pre-loads persisted DAGs into the in-memory cache at daemon startup so the first
/// `dag.create` / `dag.batch` RPC after restart never pays a cold directory-scan penalty.
pub fn warm_cache(data_dir: &Path) {
    let dir = data_dir.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("lattice-dag-warm".to_string())
        .spawn(move || {
            with_dags_mut(&dir, |_| {});
        });
}

fn dag_persist_tx() -> &'static std::sync::mpsc::Sender<(PathBuf, LiveDag)> {
    static TX: OnceLock<std::sync::mpsc::Sender<(PathBuf, LiveDag)>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, LiveDag)>();
        let _ = std::thread::Builder::new()
            .name("lattice-dag-persist".to_string())
            .spawn(move || {
                while let Ok((data_dir, dag)) = rx.recv() {
                    let _ = persist_dag_sync(&data_dir, &dag);
                }
            });
        tx
    })
}

fn persist_dag_sync(data_dir: &Path, dag: &LiveDag) -> Result<(), String> {
    let dir = dags_dir(data_dir);
    lattice_core::platform::ensure_private_dir(&dir).map_err(|e| e.to_string())?;
    let safe_id: String = dag
        .dag_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    let path = dir.join(format!("{safe_id}.json"));
    let bytes = serde_json::to_vec_pretty(dag).map_err(|e| e.to_string())?;
    lattice_core::platform::write_private_atomic(&path, &bytes).map_err(|e| e.to_string())?;
    mirror_per_pane_dag_v1(data_dir, dag);
    Ok(())
}

fn persist_dag(data_dir: &Path, dag: &LiveDag) -> Result<(), String> {
    // Enqueue onto ordered FIFO background writer so RPC latency stays sub-millisecond (<1ms)
    // under high concurrency without holding `dag_cache()` across atomic disk renames.
    if dag_persist_tx()
        .send((data_dir.to_path_buf(), dag.clone()))
        .is_err()
    {
        return persist_dag_sync(data_dir, dag);
    }
    Ok(())
}

/// Parses compact DAG shorthand: `id:Title>dep1+dep2@Owner,n2:Step 2>id@backend`.
pub fn parse_nodes_shorthand(raw: &str) -> Result<Vec<DagNode>, String> {
    let mut nodes = Vec::new();
    let mut seen = HashSet::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        // Split optional `@Owner` from the right
        let (before_owner, owner) = if let Some((lhs, rhs)) = item.rsplit_once('@') {
            (lhs.trim(), rhs.trim().to_string())
        } else {
            (item, String::new())
        };
        // Split optional `>dep1+dep2`
        let (before_deps, deps) = if let Some((lhs, rhs)) = before_owner.split_once('>') {
            let d: Vec<String> = rhs
                .split('+')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            (lhs.trim(), d)
        } else {
            (before_owner, Vec::new())
        };
        let (id, title) = if let Some((lhs, rhs)) = before_deps.split_once(':') {
            (lhs.trim().to_string(), rhs.trim().to_string())
        } else {
            (before_deps.trim().to_string(), before_deps.trim().to_string())
        };
        if id.is_empty() {
            return Err(format!("empty DAG node id in '{item}'"));
        }
        if !seen.insert(id.clone()) {
            return Err(format!("duplicate DAG node id '{id}'"));
        }
        nodes.push(DagNode {
            id,
            title: if title.is_empty() {
                before_deps.trim().to_string()
            } else {
                title
            },
            status: "pending".to_string(),
            depends_on: deps,
            owner,
            note: String::new(),
            started_at_ms: None,
            finished_at_ms: None,
            duration_ms: None,
            attempts: 0,
            artifacts: Vec::new(),
        });
    }
    if nodes.is_empty() {
        return Err("DAG must contain at least one node".to_string());
    }
    validate_acyclic(&nodes)?;
    Ok(nodes)
}

pub fn validate_acyclic(nodes: &[DagNode]) -> Result<(), String> {
    let ids: HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    let mut in_degree: HashMap<&str, usize> = HashMap::new();
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for n in nodes {
        in_degree.entry(n.id.as_str()).or_insert(0);
        for dep in &n.depends_on {
            if !ids.contains(dep.as_str()) {
                return Err(format!(
                    "DAG node '{}' depends on unknown node '{}'",
                    n.id, dep
                ));
            }
            if dep == &n.id {
                return Err(format!("DAG node '{}' cannot depend on itself", n.id));
            }
            adj.entry(dep.as_str()).or_default().push(n.id.as_str());
            *in_degree.entry(n.id.as_str()).or_insert(0) += 1;
        }
    }
    let mut q: VecDeque<&str> = in_degree
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(&id, _)| id)
        .collect();
    let mut visited = 0usize;
    while let Some(u) = q.pop_front() {
        visited += 1;
        if let Some(nexts) = adj.get(u) {
            for &v in nexts {
                if let Some(d) = in_degree.get_mut(v) {
                    *d -= 1;
                    if *d == 0 {
                        q.push_back(v);
                    }
                }
            }
        }
    }
    if visited != nodes.len() {
        return Err("DAG contains a dependency cycle".to_string());
    }
    Ok(())
}

fn is_node_complete(status: &str) -> bool {
    matches!(status, "done" | "pass" | "skipped")
}

pub fn ready_nodes(dag: &LiveDag) -> Vec<&DagNode> {
    let status_map: HashMap<&str, &str> = dag
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n.status.as_str()))
        .collect();
    dag.nodes
        .iter()
        .filter(|n| n.status == "pending")
        .filter(|n| {
            n.depends_on
                .iter()
                .all(|dep| status_map.get(dep.as_str()).is_some_and(|s| is_node_complete(s)))
        })
        .collect()
}

pub fn dag_summary_json(dag: &LiveDag) -> Value {
    let total = dag.nodes.len();
    let done = dag.nodes.iter().filter(|n| is_node_complete(&n.status)).count();
    let running = dag.nodes.iter().filter(|n| n.status == "running").count();
    let failed = dag.nodes.iter().filter(|n| n.status == "failed").count();
    let ready: Vec<Value> = ready_nodes(dag)
        .into_iter()
        .map(|n| json!({ "id": n.id, "title": n.title, "owner": n.owner }))
        .collect();
    json!({
        "ok": true,
        "version": dag.version,
        "dag_id": dag.dag_id,
        "name": dag.name,
        "workspace": dag.workspace,
        "progress": {
            "done": done,
            "running": running,
            "failed": failed,
            "pending": total.saturating_sub(done + running + failed),
            "total": total,
            "complete": total > 0 && done == total,
        },
        "ready_nodes": ready,
        "nodes": dag.nodes,
        "updated_at_ms": dag.updated_at_ms,
    })
}

pub fn create_dag(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let name = params
        .get("name")
        .or_else(|| params.get("title"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Workflow DAG")
        .to_string();
    let workspace = params
        .get("workspace")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let dag_id = params
        .get("dag_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("dag_{}", &Uuid::new_v4().simple().to_string()[..8]));

    let nodes = if let Some(spec) = params.get("nodes").and_then(|v| v.as_str()) {
        parse_nodes_shorthand(spec)?
    } else if let Some(arr) = params.get("nodes").and_then(|v| v.as_array()) {
        let mut parsed = Vec::with_capacity(arr.len());
        let mut seen = HashSet::new();
        for item in arr {
            let id = item["id"].as_str().unwrap_or("").trim().to_string();
            if id.is_empty() || !seen.insert(id.clone()) {
                return Err(format!("invalid or duplicate DAG node id '{id}'"));
            }
            let title = item["title"].as_str().unwrap_or(&id).trim().to_string();
            let owner = item["owner"].as_str().unwrap_or("").trim().to_string();
            let depends_on: Vec<String> = item["depends_on"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            parsed.push(DagNode {
                id,
                title,
                status: "pending".to_string(),
                depends_on,
                owner,
                note: String::new(),
                started_at_ms: None,
                finished_at_ms: None,
                duration_ms: None,
                attempts: 0,
                artifacts: Vec::new(),
            });
        }
        if parsed.is_empty() {
            return Err("DAG must contain at least one node".to_string());
        }
        validate_acyclic(&parsed)?;
        parsed
    } else {
        return Err("missing params.nodes (shorthand string or node array)".to_string());
    };

    let seat_id = params
        .get("seat_id")
        .or_else(|| params.get("_caller_seat_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let now = now_ms();
    let dag = LiveDag {
        version: "lattice.dag/v1".to_string(),
        dag_id: dag_id.clone(),
        name,
        workspace,
        seat_id,
        created_at_ms: now,
        updated_at_ms: now,
        nodes,
    };
    persist_dag(data_dir, &dag)?;
    let out = dag_summary_json(&dag);
    with_dags_mut(data_dir, |map| {
        map.insert(dag_id, dag);
    });
    Ok(out)
}

fn seat_hint_from_params(params: &Value) -> Option<&str> {
    params
        .get("_caller_seat_id")
        .or_else(|| params.get("seat_id"))
        .or_else(|| params.get("target"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn select_dag_id(
    map: &HashMap<String, LiveDag>,
    requested: Option<&str>,
    seat_hint: Option<&str>,
) -> Result<String, String> {
    if let Some(id) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if map.contains_key(id) {
            return Ok(id.to_string());
        }
        // Match by name fallback (prefer most recently updated if multiple share a name)
        if let Some(found) = map
            .values()
            .filter(|d| d.name.eq_ignore_ascii_case(id))
            .max_by_key(|d| d.updated_at_ms)
        {
            return Ok(found.dag_id.clone());
        }
        return Err(format!("DAG '{id}' not found"));
    }
    // Prefer the most recently updated DAG owned by this caller's seat_id when multiple
    // agents operate concurrently on the same host and omit `dag_id`.
    if let Some(sh) = seat_hint.map(str::trim).filter(|s| !s.is_empty())
        && let Some(owned) = map
            .values()
            .filter(|d| d.seat_id.eq_ignore_ascii_case(sh))
            .max_by_key(|d| d.updated_at_ms)
    {
        return Ok(owned.dag_id.clone());
    }
    map.values()
        .max_by_key(|d| d.updated_at_ms)
        .map(|d| d.dag_id.clone())
        .ok_or_else(|| "no active DAG found; create one with dag.create".to_string())
}

fn apply_node_transition(
    dag: &mut LiveDag,
    node_id: &str,
    action: &str,
    owner: Option<&str>,
    note: Option<&str>,
) -> Result<(), String> {
    let idx = dag
        .nodes
        .iter()
        .position(|n| n.id.eq_ignore_ascii_case(node_id))
        .ok_or_else(|| format!("DAG node '{node_id}' not found in '{}'", dag.dag_id))?;

    let act = action.trim().to_ascii_lowercase();
    let now = now_ms();

    // Dependency guard on `start` and atomic `run`/`complete`
    if matches!(act.as_str(), "start" | "running" | "run" | "complete") {
        let status_map: HashMap<String, String> = dag
            .nodes
            .iter()
            .map(|n| (n.id.clone(), n.status.clone()))
            .collect();
        let unmet: Vec<String> = dag.nodes[idx]
            .depends_on
            .iter()
            .filter(|dep| !status_map.get(*dep).is_some_and(|s| is_node_complete(s)))
            .cloned()
            .collect();
        if !unmet.is_empty() {
            return Err(format!(
                "cannot start node '{}' before dependencies complete: [{}]",
                dag.nodes[idx].id,
                unmet.join(", ")
            ));
        }
    }

    let target_id = dag.nodes[idx].id.clone();
    {
        let n = &mut dag.nodes[idx];
        if let Some(o) = owner.map(str::trim).filter(|s| !s.is_empty()) {
            n.owner = o.to_string();
        }
        if let Some(nt) = note.map(str::trim).filter(|s| !s.is_empty()) {
            n.note = nt.to_string();
        }
        match act.as_str() {
            "start" | "running" => {
                n.status = "running".to_string();
                n.started_at_ms = Some(now);
                n.finished_at_ms = None;
                n.attempts = n.attempts.saturating_add(1);
            }
            "run" | "complete" => {
                // Atomic start + done transition for ready nodes (1 op instead of start:x,pass:x)
                n.status = "done".to_string();
                let st = n.started_at_ms.unwrap_or(now);
                n.started_at_ms = Some(st);
                n.finished_at_ms = Some(now);
                n.attempts = n.attempts.saturating_add(1);
                n.duration_ms = Some(now.saturating_sub(st).max(0) as u64);
            }
            "done" | "pass" | "completed" | "ok" => {
                n.status = "done".to_string();
                n.finished_at_ms = Some(now);
                if let Some(st) = n.started_at_ms {
                    n.duration_ms = Some(now.saturating_sub(st).max(0) as u64);
                }
            }
            "fail" | "failed" => {
                n.status = "failed".to_string();
                n.finished_at_ms = Some(now);
                if let Some(st) = n.started_at_ms {
                    n.duration_ms = Some(now.saturating_sub(st).max(0) as u64);
                }
            }
            "skip" | "skipped" => {
                n.status = "skipped".to_string();
                n.finished_at_ms = Some(now);
            }
            "rework" | "reset" | "pending" => {
                n.status = "pending".to_string();
                n.started_at_ms = None;
                n.finished_at_ms = None;
                n.duration_ms = None;
            }
            "note" => {}
            other => {
                return Err(format!(
                    "unknown DAG action '{other}'; expected start|done|pass|fail|skip|rework|note"
                ));
            }
        }
    }

    // On `rework`, cascade reset downstream dependents back to pending
    if act == "rework" {
        let mut to_reset = VecDeque::new();
        to_reset.push_back(target_id);
        let mut seen = HashSet::new();
        while let Some(curr) = to_reset.pop_front() {
            for n in &mut dag.nodes {
                if n.depends_on.iter().any(|d| d == &curr) && seen.insert(n.id.clone()) {
                    n.status = "pending".to_string();
                    n.started_at_ms = None;
                    n.finished_at_ms = None;
                    n.duration_ms = None;
                    to_reset.push_back(n.id.clone());
                }
            }
        }
    }

    dag.updated_at_ms = now;
    Ok(())
}

pub fn set_dag_node(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let dag_req = params
        .get("dag_id")
        .or_else(|| params.get("dag"))
        .and_then(|v| v.as_str());
    let node_id = params
        .get("node")
        .or_else(|| params.get("node_id"))
        .or_else(|| params.get("id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing params.node".to_string())?;
    let action = params
        .get("action")
        .or_else(|| params.get("status"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing params.action".to_string())?;
    let owner = params.get("owner").and_then(|v| v.as_str());
    let note = params
        .get("note")
        .or_else(|| params.get("result"))
        .or_else(|| params.get("reason"))
        .and_then(|v| v.as_str());

    let seat_hint = seat_hint_from_params(params);
    let (summary, unlocked) = with_dags_mut(data_dir, |map| -> Result<(Value, Vec<Value>), String> {
        let dag_id = select_dag_id(map, dag_req, seat_hint)?;
        let dag = map.get_mut(&dag_id).unwrap();
        let before_ready: HashSet<String> = ready_nodes(dag).iter().map(|n| n.id.clone()).collect();
        apply_node_transition(dag, node_id, action, owner, note)?;
        persist_dag(data_dir, dag)?;
        let unlocked: Vec<Value> = ready_nodes(dag)
            .into_iter()
            .filter(|n| !before_ready.contains(&n.id))
            .map(|n| json!({ "id": n.id, "title": n.title, "owner": n.owner }))
            .collect();
        Ok((dag_summary_json(dag), unlocked))
    })?;

    let mut out = summary;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("unlocked_ready_nodes".to_string(), json!(unlocked));
    }
    Ok(out)
}

pub fn rework_dag_node(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let mut reworked = params.clone();
    if let Some(obj) = reworked.as_object_mut() {
        obj.insert("action".to_string(), json!("rework"));
    }
    set_dag_node(data_dir, &reworked)
}

fn starts_with_batch_op(s: &str) -> bool {
    let trimmed = s.trim_start();
    let Some((verb, rest)) = trimmed.split_once(':') else {
        return false;
    };
    if rest.trim_start().is_empty() {
        return false;
    }
    matches!(
        verb.trim().to_ascii_lowercase().as_str(),
        "start"
            | "run"
            | "running"
            | "in_progress"
            | "pass"
            | "done"
            | "complete"
            | "completed"
            | "ok"
            | "fail"
            | "failed"
            | "error"
            | "skip"
            | "skipped"
            | "reset"
            | "pending"
            | "rework"
            | "blocked"
            | "block"
    )
}

/// Splits a shorthand `dag.batch` ops string (e.g. `"pass:spec=\"HMAC, router\",start:code"`)
/// on unescaped, unquoted `,` or `;` ONLY at boundaries followed by a recognized `action:node`
/// prefix so commas, semicolons, quotes, and escaped separators inside `=result` notes never
/// corrupt the batch op list.
fn split_batch_ops(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let bytes = raw.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = Some(b);
            continue;
        }
        if b == b',' || b == b';' {
            let after = &raw[idx + 1..];
            if starts_with_batch_op(after) {
                let seg = raw[start..idx].trim();
                if !seg.is_empty() {
                    parts.push(seg);
                }
                start = idx + 1;
            }
        }
    }
    let tail = raw[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn unescape_batch_note(raw: &str) -> String {
    let trimmed = raw.trim();
    let inner = if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    ',' | ';' | '=' | '@' | ':' | '"' | '\'' | '\\' => out.push(next),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn batch_dag_ops(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let dag_req = params
        .get("dag_id")
        .or_else(|| params.get("dag"))
        .and_then(|v| v.as_str());
    let dry_run = params
        .get("dry_run")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // Support BOTH shorthand string `"start:a,done:a=ok"` AND structured JSON array
    // `[{"action":"start","node":"a"}, ...]` (either as a native JSON array or a JSON-stringified array).
    let parsed_array: Option<Vec<Value>> = match params.get("ops") {
        Some(Value::Array(arr)) if !arr.is_empty() => Some(arr.clone()),
        Some(Value::String(s)) if s.trim_start().starts_with('[') => {
            serde_json::from_str::<Vec<Value>>(s.trim()).ok()
        }
        _ => None,
    };
    let ops_str = if parsed_array.is_none() {
        Some(
            params
                .get("ops")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "missing params.ops (e.g. 'done:a=ok,start:b@backend')".to_string()
                })?,
        )
    } else {
        None
    };

    let seat_hint = seat_hint_from_params(params);
    let (summary, unlocked, applied_count) =
        with_dags_mut(data_dir, |map| -> Result<(Value, Vec<Value>, usize), String> {
            let dag_id = select_dag_id(map, dag_req, seat_hint)?;
            let mut working = map.get(&dag_id).unwrap().clone();
            let before_ready: HashSet<String> =
                ready_nodes(&working).iter().map(|n| n.id.clone()).collect();
            let mut applied_count = 0usize;

            if let Some(arr) = &parsed_array {
                for item in arr {
                    let act = item
                        .get("action")
                        .or_else(|| item.get("op"))
                        .or_else(|| item.get("status"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| format!("invalid batch op object '{item}'; missing action"))?;
                    let node_id = item
                        .get("node")
                        .or_else(|| item.get("node_id"))
                        .or_else(|| item.get("id"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| format!("invalid batch op object '{item}'; missing node"))?;
                    let owner = item.get("owner").and_then(|v| v.as_str());
                    let note = item
                        .get("result")
                        .or_else(|| item.get("note"))
                        .or_else(|| item.get("reason"))
                        .and_then(|v| v.as_str());
                    apply_node_transition(&mut working, node_id, act, owner, note)?;
                    applied_count += 1;
                }
            } else if let Some(s) = ops_str {
                for part in split_batch_ops(s) {
                    let (op_and_node, note_owned) = if let Some((lhs, rhs)) = part.split_once('=') {
                        (lhs.trim(), Some(unescape_batch_note(rhs)))
                    } else {
                        (part, None)
                    };
                    let (op_and_id, owner) = if let Some((lhs, rhs)) = op_and_node.rsplit_once('@')
                    {
                        (lhs.trim(), Some(rhs.trim()))
                    } else {
                        (op_and_node, None)
                    };
                    let (act, node_id) = op_and_id
                        .split_once(':')
                        .ok_or_else(|| format!("invalid batch op '{part}'; expected action:node"))?;
                    apply_node_transition(
                        &mut working,
                        node_id.trim(),
                        act.trim(),
                        owner,
                        note_owned.as_deref(),
                    )?;
                    applied_count += 1;
                }
            }
            if !dry_run {
                persist_dag(data_dir, &working)?;
            }
            let unlocked: Vec<Value> = ready_nodes(&working)
                .into_iter()
                .filter(|n| !before_ready.contains(&n.id))
                .map(|n| json!({ "id": n.id, "title": n.title, "owner": n.owner }))
                .collect();
            let sum = dag_summary_json(&working);
            if !dry_run {
                map.insert(dag_id, working);
            }
            Ok((sum, unlocked, applied_count))
        })?;

    let mut out = summary;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("unlocked_ready_nodes".to_string(), json!(unlocked));
        obj.insert("applied_ops".to_string(), json!(applied_count));
        if dry_run {
            obj.insert("dry_run".to_string(), json!(true));
        }
    }
    Ok(out)
}

pub fn get_dag_status(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let dag_req = params
        .get("dag_id")
        .or_else(|| params.get("dag"))
        .and_then(|v| v.as_str());
    let seat_hint = seat_hint_from_params(params);
    with_dags_mut(data_dir, |map| {
        let dag_id = select_dag_id(map, dag_req, seat_hint)?;
        Ok(dag_summary_json(map.get(&dag_id).unwrap()))
    })
}

pub fn list_dags(data_dir: &Path) -> Value {
    with_dags_mut(data_dir, |map| {
        let mut by_ts: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
        for dag in map.values() {
            let total = dag.nodes.len();
            let done = dag.nodes.iter().filter(|n| is_node_complete(&n.status)).count();
            by_ts.entry(-dag.updated_at_ms).or_default().push(json!({
                "dag_id": dag.dag_id,
                "name": dag.name,
                "workspace": dag.workspace,
                "done": done,
                "total": total,
                "ready_count": ready_nodes(dag).len(),
                "updated_at_ms": dag.updated_at_ms,
            }));
        }
        let dags: Vec<Value> = by_ts.into_values().flatten().collect();
        json!({ "ok": true, "dags": dags, "total": dags.len() })
    })
}

pub fn reset_dag(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let dag_req = params
        .get("dag_id")
        .or_else(|| params.get("dag"))
        .and_then(|v| v.as_str());
    let seat_hint = seat_hint_from_params(params);
    with_dags_mut(data_dir, |map| {
        let dag_id = select_dag_id(map, dag_req, seat_hint)?;
        let dag = map.get_mut(&dag_id).unwrap();
        for n in &mut dag.nodes {
            n.status = "pending".to_string();
            n.started_at_ms = None;
            n.finished_at_ms = None;
            n.duration_ms = None;
            n.note.clear();
        }
        dag.updated_at_ms = now_ms();
        persist_dag(data_dir, dag)?;
        Ok(dag_summary_json(dag))
    })
}

pub fn delete_dag(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let dag_req = params
        .get("dag_id")
        .or_else(|| params.get("dag"))
        .or_else(|| params.get("name"))
        .and_then(|v| v.as_str());
    let seat_hint = seat_hint_from_params(params);
    with_dags_mut(data_dir, |map| {
        let dag_id = select_dag_id(map, dag_req, seat_hint)?;
        let removed = map.remove(&dag_id);
        let safe_id: String = dag_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(64)
            .collect();
        let _ = fs::remove_file(dags_dir(data_dir).join(format!("{safe_id}.json")));
        Ok(json!({
            "ok": true,
            "deleted": removed.is_some(),
            "dag_id": dag_id,
            "name": removed.map(|d| d.name).unwrap_or_default(),
        }))
    })
}

pub fn attach_dag_artifact(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let dag_req = params
        .get("dag_id")
        .or_else(|| params.get("dag"))
        .and_then(|v| v.as_str());
    let node_id = params
        .get("node_id")
        .or_else(|| params.get("node"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing params.node_id".to_string())?;
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("artifact")
        .to_string();
    let path_str = params
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut sha = params
        .get("sha256")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if sha.is_empty() && !path_str.is_empty()
        && let Ok(bytes) = fs::read(&path_str)
    {
        sha = crate::agent_tools::sha256_hex(&bytes);
    }
    let kind = params
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let summary = params
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let output = params
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(4096)
        .collect::<String>();
    let metrics = params.get("metrics").cloned().filter(|v| !v.is_null());
    let seat_hint = seat_hint_from_params(params);

    with_dags_mut(data_dir, |map| {
        let dag_id = select_dag_id(map, dag_req, seat_hint)?;
        let dag = map.get_mut(&dag_id).unwrap();
        let node = dag
            .nodes
            .iter_mut()
            .find(|n| n.id.eq_ignore_ascii_case(node_id))
            .ok_or_else(|| format!("DAG node '{node_id}' not found in '{dag_id}'"))?;
        let resolved_node_id = node.id.clone();
        let artifact = DagArtifact {
            name,
            path: path_str,
            sha256: sha,
            kind,
            summary,
            output,
            metrics,
            attached_at_ms: now_ms(),
        };
        node.artifacts.push(artifact.clone());
        let total_artifacts = node.artifacts.len();
        dag.updated_at_ms = now_ms();
        let dag_id_out = dag.dag_id.clone();
        persist_dag(data_dir, dag)?;
        Ok(json!({
            "ok": true,
            "dag_id": dag_id_out,
            "node_id": resolved_node_id,
            "artifact": artifact,
            "total_artifacts": total_artifacts,
        }))
    })
}

pub fn inspect_dag_node(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let dag_req = params
        .get("dag_id")
        .or_else(|| params.get("dag"))
        .or_else(|| params.get("name"))
        .and_then(|v| v.as_str());
    let node_req = params
        .get("node_id")
        .or_else(|| params.get("node"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let seat_hint = seat_hint_from_params(params);
    with_dags_mut(data_dir, |map| {
        let dag_id = select_dag_id(map, dag_req, seat_hint)?;
        let dag = map.get(&dag_id).unwrap();
        if let Some(nid) = node_req {
            let node = dag
                .nodes
                .iter()
                .find(|n| n.id.eq_ignore_ascii_case(nid))
                .ok_or_else(|| format!("DAG node '{nid}' not found in '{dag_id}'"))?;
            Ok(json!({
                "ok": true,
                "dag_id": dag.dag_id,
                "dag_name": dag.name,
                "seat_id": dag.seat_id,
                "node": node,
            }))
        } else {
            Ok(json!({
                "ok": true,
                "dag": dag,
            }))
        }
    })
}

pub fn export_dag(data_dir: &Path, params: &Value) -> Result<Value, String> {
    let dag_req = params
        .get("dag_id")
        .or_else(|| params.get("dag"))
        .or_else(|| params.get("name"))
        .and_then(|v| v.as_str());
    let seat_hint = seat_hint_from_params(params);
    with_dags_mut(data_dir, |map| {
        let dag_id = select_dag_id(map, dag_req, seat_hint)?;
        let dag = map.get(&dag_id).unwrap();
        let mut lines = vec!["flowchart LR".to_string()];
        for n in &dag.nodes {
            let safe_title = n.title.replace('"', "'");
            let badge = match n.status.as_str() {
                "done" | "passed" | "pass" => "✓",
                "running" | "in_progress" => "▶",
                "failed" | "fail" => "✗",
                _ => "○",
            };
            lines.push(format!("    {}[\"{} {} ({})\"]", n.id, badge, safe_title, n.status));
            for dep in &n.depends_on {
                lines.push(format!("    {} --> {}", dep, n.id));
            }
        }
        Ok(json!({
            "ok": true,
            "dag_id": dag.dag_id,
            "name": dag.name,
            "mermaid": lines.join("\n"),
            "json": dag,
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_dag_ops_accepts_shorthand_and_json_arrays_and_rework_cascades() {
        let tmp = std::env::temp_dir().join(format!("lattice_dag_test_{}", uuid::Uuid::new_v4().simple()));
        let created = create_dag(
            &tmp,
            &json!({
                "name": "test-dag",
                "nodes": "spec:Spec,code:Code>spec,ship:Ship>code"
            }),
        )
        .unwrap();
        let dag_id = created["dag_id"].as_str().unwrap().to_string();

        // 1) JSON-stringified array ops (exact format OpenCode agents occasionally pass)
        let json_ops = json!([
            { "action": "start", "node": "spec" },
            { "action": "pass", "node": "spec", "result": "spec ok" },
            { "action": "start", "node": "code" },
            { "action": "pass", "node": "code", "result": "code ok" }
        ])
        .to_string();
        let b1 = batch_dag_ops(&tmp, &json!({ "dag": dag_id, "ops": json_ops })).unwrap();
        assert_eq!(b1["progress"]["done"].as_u64(), Some(2));

        // 2) Native JSON array ops
        let b2 = batch_dag_ops(
            &tmp,
            &json!({
                "dag_id": dag_id,
                "ops": [
                    { "action": "start", "node": "ship" },
                    { "action": "pass", "node": "ship", "result": "shipped" }
                ]
            }),
        )
        .unwrap();
        assert_eq!(b2["progress"]["done"].as_u64(), Some(3));

        // 3) Native dag.rework resets `code` AND downstream `ship` back to pending
        let rw = rework_dag_node(
            &tmp,
            &json!({ "dag": dag_id, "node_id": "code", "reason": "fix edge case" }),
        )
        .unwrap();
        assert_eq!(rw["progress"]["done"].as_u64(), Some(1));

        // 4) Shorthand ops with commas & semicolons inside `=result` notes never corrupt parsing
        let b3 = batch_dag_ops(
            &tmp,
            &json!({
                "dag_id": dag_id,
                "ops": "start:code, pass:code=HMAC verifier, topic router, retry/DLQ worker; start:ship, pass:ship=status delivered, inbox checked"
            }),
        )
        .unwrap();
        assert_eq!(b3["progress"]["done"].as_u64(), Some(3));

        // 5) Atomic `run` verb + dependency guard + quoted/escaped notes + `dry_run: true`
        let c2 = create_dag(
            &tmp,
            &json!({
                "name": "dry-run-dag",
                "nodes": "a:Alpha,b:Beta>a,c:Gamma>b"
            }),
        )
        .unwrap();
        let dag2 = c2["dag_id"].as_str().unwrap().to_string();

        // Dependency guard still blocks atomic `run:b` before `a` completes
        assert!(
            batch_dag_ops(&tmp, &json!({ "dag_id": dag2, "ops": "run:b=too-early" })).is_err()
        );

        // `dry_run: true` validates quoted & escaped `,`/`=`/`@` notes and previews unlocked nodes WITHOUT mutating!
        let dr = batch_dag_ops(
            &tmp,
            &json!({
                "dag_id": dag2,
                "dry_run": true,
                "ops": r#"run:a="12/12 passed, 0 failed @10ms", run:b=a\,b\=c\@d"#
            }),
        )
        .unwrap();
        assert_eq!(dr["dry_run"].as_bool(), Some(true));
        assert_eq!(dr["applied_ops"].as_u64(), Some(2));
        assert_eq!(dr["progress"]["done"].as_u64(), Some(2));
        assert_eq!(dr["unlocked_ready_nodes"].as_array().map(|v| v.len()), Some(1));
        assert_eq!(dr["nodes"][0]["note"].as_str(), Some("12/12 passed, 0 failed @10ms"));
        assert_eq!(dr["nodes"][1]["note"].as_str(), Some("a,b=c@d"));

        // Confirm live DAG was NOT mutated by dry_run!
        let st_after_dr = get_dag_status(&tmp, &json!({ "dag_id": dag2 })).unwrap();
        assert_eq!(st_after_dr["progress"]["done"].as_u64(), Some(0));

        // Now apply for real using atomic `run` + `complete`
        let real_b = batch_dag_ops(
            &tmp,
            &json!({
                "dag_id": dag2,
                "ops": r#"run:a="12/12 passed, 0 failed @10ms", complete:b=a\,b\=c\@d, run:c=done"#
            }),
        )
        .unwrap();
        assert_eq!(real_b["progress"]["done"].as_u64(), Some(3));
        assert_eq!(real_b["nodes"][0]["note"].as_str(), Some("12/12 passed, 0 failed @10ms"));
        assert_eq!(real_b["nodes"][1]["note"].as_str(), Some("a,b=c@d"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
