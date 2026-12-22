pub mod adapter_store;
pub mod agent_msg_store;
pub mod audit;
pub mod eval_langfuse;
pub mod eval_store;
pub mod loop_store;
pub mod memory;
pub mod mesh_policy;
pub mod queue_store;
pub mod schedule;
pub mod security_profile;
pub mod transform;
pub mod vault_store;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::SystemTime;

use fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode};
use lattice_core::domain::{
    ArtifactRef, BUILTIN_HARNESS_PROFILES, BundleGraphCycleGuard, BundleGraphEdge,
    BundleGraphNode, BundleGraphSnapshot, BundleSummary, DurableMessage, HarnessProfile,
    InferenceEndpoint, ResolvedHarnessConfig, SUPPORTED_HARNESS_PROVIDERS, SUPPORTED_WIRE_APIS,
    default_builtin_harness_profiles, resolve_harness_profile,
};
use lattice_core::utc::UtcDateTime;
use lattice_core::{STORAGE_SCHEMA_VERSION, sha256_hex};
pub use eval_langfuse::{
    AnnotationQueue, AnnotationQueueInput, AnnotationQueueItem, EVAL_TEMPLATE_KINDS,
    EvalJobConfig, EvalJobConfigInput, EvalJobExecution, EvalTemplate, EvalTemplateInput,
    SCORE_DATA_TYPES, SCORE_SOURCES, ScoreCategory, ScoreConfig, ScoreConfigInput, ScoreFilter,
    ScoreRecord, ScoreStatsEntry, ScoreUpsertInput, TraceEnvelope, TrajectoryStep,
    is_internal_eval_judge_span, normalize_score_data_type, normalize_score_source,
    normalize_template_kind, percentile_sorted, reconstruct_trace_envelopes,
};
pub use eval_store::{
    EVAL_DECISION_MODES, EvalDataset, EvalDatasetCreateInput, EvalDatasetItem,
    EvalDatasetItemInput, EvalDatasetItemUpdateInput, EvalFlagRecord, EvalJudgeConfig,
    EvalJudgeFallbackEntry, EvalJudgeStatusSnapshot, EvalResultRecord, EvalRunRecord, EvalTarget,
    EvalTargetInput, MAX_DATASET_DESCRIPTION_BYTES, MAX_DATASET_ITEM_BYTES,
    MAX_DATASET_ITEM_FIELD_BYTES, MAX_DATASET_ITEMS_PER_DATASET, MAX_DATASET_NAME_BYTES,
    MAX_DATASET_SCHEMA_BYTES, normalize_decision_mode, normalize_flag_on, normalize_target_scope,
};
pub use memory::{
    DEFAULT_COLD_ROLLOFF_DAYS, DEFAULT_HOT_TO_COLD_DAYS, MAX_MEMORIES_PER_SCOPE,
    MAX_MEMORY_CONTENT_BYTES, MAX_MEMORY_EMBEDDING_DIMS, MAX_MEMORY_SCOPE_KEY_BYTES,
    MAX_MEMORY_TAG_BYTES, MAX_MEMORY_TAGS, MAX_MEMORY_TITLE_BYTES, MEMORY_CATEGORIES,
    MEMORY_SCOPES, MEMORY_TIERS, MemoryInput, MemoryMaintenanceReport, MemoryRecord,
    MemorySearchOutcome, MemoryStore,
};
pub use mesh_policy::{
    MESH_POLICY_DESCRIPTORS, MESH_POLICY_STORAGE_KEY, MeshPolicyDescriptor, MeshRbacPolicy,
};
pub use audit::{
    AuditEntry, AuditSeverity, AuditVerifyReport, append_audit_event, append_audit_event_to,
    default_audit_log_path, read_audit_tail, redact_audit_text, verify_audit_chain,
};
pub use security_profile::{
    ACTIVE_PROFILE_STORAGE_KEY, CUSTOM_PROFILES_STORAGE_KEY, SandboxProfileMode, SecurityProfile,
    apply_profile, builtin_security_profiles, delete_custom_profile, find_builtin_profile,
    list_all_profiles, load_active_profile_name, load_custom_profiles, normalize_profile_name,
    profile_policy_drift, resolve_profile, save_active_profile_name,
    save_current_as_custom_profile,
};
pub use adapter_store::{
    ADAPTER_PAGINATION_MODES, ADAPTER_PROTOCOLS, AdapterPaginationConfig, AdapterRedirectPolicy,
    AdapterRetryConfig, ApiAdapterAuth, ApiAdapterConfig, ApiAdapterTls, ApiAdapterUpsertInput,
    MAX_ADAPTER_PROTO_FIELDS, normalize_adapter_name, normalize_adapter_protocol,
};
pub use agent_msg_store::{
    AGENT_MSG_TERMINAL_RETENTION_MS, AGENT_MSG_TERMINAL_RETENTION_SECS,
    AgentMessageEnqueueInput, AgentMessageMaintenanceReport, DEFAULT_AGENT_MSG_LEASE_MS,
    DEFAULT_AGENT_MSG_TTL_MS, MAX_ACTIVE_AGENT_MESSAGES_PER_SEAT, MAX_AGENT_MSG_PAYLOAD_BYTES,
    MAX_AGENT_MSG_TEXT_BYTES, MAX_AGENT_MSG_TTL_MS, QueuedAgentMessage,
};
pub use loop_store::{
    AdapterCursorState, FlowSpec, FlowUpsertInput, LOOP_RUN_LOG_TTL_MS, LoopActionConfig,
    LoopSourceConfig, MAX_CURSOR_CHECKPOINT_BYTES, MAX_FLOW_MANIFEST_BYTES,
    MAX_LOOP_RUN_LOGS_GLOBAL, MAX_LOOP_RUN_LOGS_PER_LOOP, MAX_WEBHOOK_BODY_BYTES_CAP,
    NATIVE_LOOP_KINDS, NativeLoopConfig, NativeLoopRunLog, NativeLoopUpsertInput,
    WEBHOOK_AUTH_FORMATS, WEBHOOK_AUTH_MODES, WebhookConfig, WebhookUpsertInput,
    normalize_flow_name, normalize_loop_name, normalize_webhook_slug,
};
pub use queue_store::{
    DEFAULT_COMPLETED_RETENTION_MS, DEFAULT_IDEMPOTENCY_TTL_MS, MAX_JOB_TYPE_BYTES,
    MAX_QUEUE_DEPTH_HARD_CAP, MAX_QUEUES_PER_SEAT, MAX_WORK_QUEUE_PAYLOAD_BYTES,
    QueueMaintenanceReport, SeatScope, WorkQueueConfig, WorkQueueCreateInput, WorkQueueJob,
    WorkQueuePushInput, WorkQueueStats, adapter_owns_namespace, can_adapter_access_queue,
    canonical_seat_slug, normalize_job_type, normalize_queue_name, now_epoch_ms,
};
pub use transform::{
    FilterExpr, FilterOp, FilterRule, MAX_FILTER_DEPTH, MAX_FILTER_PREDICATES,
    MAX_REGEX_PATTERN_BYTES, MAX_ROUTE_RULES, MAX_TRANSFORM_OPS, RouteMatchMode, RouteRule,
    TransformSpec, validate_dot_path, validate_filter_expr, validate_route_rules,
    validate_target_queue_ref, validate_transform_spec,
};
pub use vault_store::{
    VAULT_SECRET_KINDS, VaultSecretMeta, VaultSecretWriteInput, normalize_secret_kind,
    normalize_secret_name,
};
pub use schedule::{CronSchedule, CronScheduleInput, ParsedCron};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

/// Pure-Rust embedded LSM-tree storage engine (`fjall`), zero C/SQLite dependencies,
/// with physically separated `memories_hot` and `memories_cold` keyspaces and native
/// concurrent multi-writer + MVCC read snapshots.
pub const STORAGE_ENGINE_ID: &str = "fjall-lsm-pure-rust";
/// Default and hard maximum retention for local traces (7 days max for aggressive roll-off).
pub const DEFAULT_TRACE_RETENTION_DAYS: u32 = 7;
pub const MAX_TRACE_RETENTION_DAYS: u32 = 7;
/// Hard ceiling on stored trace spans so high-volume coding harnesses cannot bloat disk.
pub const DEFAULT_TRACE_MAX_SPANS: usize = 10_000;
/// Default loopback port for the built-in OTLP/HTTP-JSON trace ingest receiver.
pub const DEFAULT_OTLP_INGEST_PORT: u16 = 4318;

const MAX_TRACE_ATTR_STRING_BYTES: usize = 2_048;
const MAX_TRACE_ATTR_TOTAL_BYTES: usize = 16_384;

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...[truncated {}B]", &s[..end], s.len() - end)
}

fn cap_trace_value_strings(val: &Value, depth: u8) -> Value {
    if depth >= 6 {
        return Value::String("[truncated depth]".to_string());
    }
    match val {
        Value::String(s) if s.len() > MAX_TRACE_ATTR_STRING_BYTES => {
            Value::String(truncate_utf8_bytes(s, MAX_TRACE_ATTR_STRING_BYTES))
        }
        Value::Array(arr) => {
            let cap = arr.len().min(64);
            Value::Array(
                arr.iter()
                    .take(cap)
                    .map(|v| cap_trace_value_strings(v, depth + 1))
                    .collect(),
            )
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len().min(64));
            for (k, v) in map.iter().take(64) {
                out.insert(k.clone(), cap_trace_value_strings(v, depth + 1));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn cap_trace_attributes(val: &Value) -> Value {
    let capped = cap_trace_value_strings(val, 0);
    if let Ok(raw) = serde_json::to_vec(&capped)
        && raw.len() > MAX_TRACE_ATTR_TOTAL_BYTES
    {
        let preview = String::from_utf8_lossy(&raw[..raw.len().min(1024)]).into_owned();
        return json!({
            "_truncated": true,
            "_orig_bytes": raw.len(),
            "preview": preview,
        });
    }
    capped
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage engine error: {0}")]
    Engine(#[from] fjall::Error),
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
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("capacity exceeded: {0}")]
    CapacityExceeded(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AutomationMaintenanceReport {
    pub queues: QueueMaintenanceReport,
    pub pruned_loop_runs: usize,
    pub pruned_webhook_nonces: usize,
    pub agent_messages: AgentMessageMaintenanceReport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredBundle {
    bundle_id: String,
    version: String,
    name: String,
    description: String,
    invocation_criteria: String,
    tags: Vec<String>,
    source_yaml: String,
    canonical_doc: Value,
    content_sha256: String,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRun {
    run_id: String,
    bundle_id: String,
    bundle_version: String,
    parent_run_id: Option<String>,
    parent_step_id: Option<String>,
    status: String,
    inputs: Value,
    outputs: Option<Value>,
    error: Option<Value>,
    created_at: String,
    started_at: Option<String>,
    ended_at: Option<String>,
    updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSeat {
    seat_id: String,
    run_id: String,
    role: String,
    current_instance_id: Option<String>,
    current_harness: Option<String>,
    worktree_path: Option<String>,
    status: String,
    display_status: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAgentInstance {
    instance_id: String,
    seat_id: String,
    harness: String,
    seat_token_sha256: String,
    native_session_id: Option<String>,
    status: String,
    token_revoked_at: Option<String>,
    started_at: String,
    ended_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredStepExecution {
    run_id: String,
    step_id: String,
    branch_id: String,
    kind: String,
    status: String,
    seat_id: Option<String>,
    worktree_path: Option<String>,
    child_run_id: Option<String>,
    attempt_count: i64,
    outputs: Option<Value>,
    last_error: Option<Value>,
    order: u64,
    started_at: Option<String>,
    ended_at: Option<String>,
    updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCycleCounter {
    run_id: String,
    source_step_id: String,
    trigger: String,
    target_step_id: String,
    iterations: i64,
    max_iterations: i64,
    on_exhausted: String,
    updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCheckpoint {
    checkpoint_id: String,
    run_id: String,
    seq: i64,
    current_step_id: Option<String>,
    run_status: String,
    state: Value,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMessage {
    message_id: String,
    run_id: String,
    correlation_id: String,
    source_seat_id: String,
    destination_seat_id: String,
    msg_type: String,
    delivery_status: String,
    idempotency_key: Option<String>,
    parts: Value,
    artifacts: Value,
    created_at: String,
    acked_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredTranscript {
    run_id: String,
    seat_id: String,
    instance_id: Option<String>,
    seq: i64,
    role: String,
    content_text: String,
    structured: Value,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredArtifact {
    artifact_id: String,
    run_id: String,
    step_id: Option<String>,
    name: String,
    relative_path: String,
    mime_type: String,
    sha256: String,
    size_bytes: i64,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRecord {
    record_id: String,
    kind: String,
    run_id: String,
    step_id: Option<String>,
    seat_id: Option<String>,
    correlation_id: String,
    target_scope: String,
    status: String,
    prompt: Value,
    resolution: Option<Value>,
    created_at: String,
    resolved_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredTrace {
    span_id: String,
    trace_id: String,
    parent_span_id: Option<String>,
    bundle_id: Option<String>,
    bundle_version: Option<String>,
    run_id: Option<String>,
    seat_id: Option<String>,
    agent: Option<String>,
    correlation_id: Option<String>,
    kind: String,
    name: String,
    status: String,
    latency_ms: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cost_usd: Option<f64>,
    attributes: Value,
    started_at: String,
    ended_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SettingsFileStamp {
    exists: bool,
    mtime: Option<SystemTime>,
    len: u64,
    ino: u64,
}

struct CachedSettings {
    stamp: SettingsFileStamp,
    value: Value,
}

fn settings_file_stamp(path: &Path) -> SettingsFileStamp {
    match fs::metadata(path) {
        Ok(meta) => SettingsFileStamp {
            exists: true,
            mtime: meta.modified().ok(),
            len: meta.len(),
            #[cfg(unix)]
            ino: {
                use std::os::unix::fs::MetadataExt;
                meta.ino()
            },
            #[cfg(not(unix))]
            ino: 0,
        },
        Err(_) => SettingsFileStamp {
            exists: false,
            mtime: None,
            len: 0,
            ino: 0,
        },
    }
}

struct StorageGuard {
    db: Database,
    meta: Keyspace,
    bundles: Keyspace,
    runs: Keyspace,
    seats: Keyspace,
    instances: Keyspace,
    steps: Keyspace,
    cycles: Keyspace,
    checkpoints: Keyspace,
    messages: Keyspace,
    transcripts: Keyspace,
    artifacts: Keyspace,
    records: Keyspace,
    traces: Keyspace,
    memories_hot: Keyspace,
    memories_cold: Keyspace,
    schedules: Keyspace,
    eval_datasets: Keyspace,
    eval_dataset_items: Keyspace,
    eval_dataset_item_versions: Keyspace,
    eval_runs: Keyspace,
    eval_results: Keyspace,
    eval_targets: Keyspace,
    eval_flags: Keyspace,
    score_configs: Keyspace,
    scores: Keyspace,
    scores_by_trace: Keyspace,
    scores_by_run: Keyspace,
    eval_templates: Keyspace,
    eval_job_configs: Keyspace,
    eval_job_executions: Keyspace,
    annotation_queues: Keyspace,
    annotation_queue_items: Keyspace,
    work_queues: Keyspace,
    work_queue_jobs: Keyspace,
    work_queue_idempotency: Keyspace,
    vault_secrets: Keyspace,
    api_adapters: Keyspace,
    native_loops: Keyspace,
    native_loop_runs: Keyspace,
    adapter_cursors: Keyspace,
    webhooks: Keyspace,
    webhook_replay_nonces: Keyspace,
    flow_specs: Keyspace,
    agent_messages: Keyspace,
    agent_messages_inbox: Keyspace,
    agent_messages_by_corr: Keyspace,
    settings_cache: Mutex<Option<CachedSettings>>,
    unacked_outbox_count: AtomicI64,
    pending_agent_msg_counts: Arc<std::sync::RwLock<HashMap<String, usize>>>,
    active_sent_agent_msg_counts: Arc<std::sync::RwLock<HashMap<String, usize>>>,
}

static OPEN_STORES: OnceLock<Mutex<HashMap<PathBuf, Weak<StorageGuard>>>> = OnceLock::new();

#[derive(Clone)]
pub struct Storage {
    _guard: Arc<StorageGuard>,
    db: Database,
    meta: Keyspace,
    bundles: Keyspace,
    runs: Keyspace,
    seats: Keyspace,
    instances: Keyspace,
    steps: Keyspace,
    cycles: Keyspace,
    checkpoints: Keyspace,
    messages: Keyspace,
    transcripts: Keyspace,
    artifacts: Keyspace,
    records: Keyspace,
    traces: Keyspace,
    memories_hot: Keyspace,
    memories_cold: Keyspace,
    schedules: Keyspace,
    eval_datasets: Keyspace,
    eval_dataset_items: Keyspace,
    eval_dataset_item_versions: Keyspace,
    eval_runs: Keyspace,
    eval_results: Keyspace,
    eval_targets: Keyspace,
    eval_flags: Keyspace,
    score_configs: Keyspace,
    scores: Keyspace,
    scores_by_trace: Keyspace,
    scores_by_run: Keyspace,
    eval_templates: Keyspace,
    eval_job_configs: Keyspace,
    eval_job_executions: Keyspace,
    annotation_queues: Keyspace,
    annotation_queue_items: Keyspace,
    work_queues: Keyspace,
    work_queue_jobs: Keyspace,
    work_queue_idempotency: Keyspace,
    vault_secrets: Keyspace,
    api_adapters: Keyspace,
    native_loops: Keyspace,
    native_loop_runs: Keyspace,
    adapter_cursors: Keyspace,
    webhooks: Keyspace,
    webhook_replay_nonces: Keyspace,
    flow_specs: Keyspace,
    agent_messages: Keyspace,
    agent_messages_inbox: Keyspace,
    agent_messages_by_corr: Keyspace,
    data_dir: PathBuf,
}

impl Storage {
    fn from_guard(guard: Arc<StorageGuard>, data_dir: PathBuf) -> Self {
        Self {
            db: guard.db.clone(),
            meta: guard.meta.clone(),
            bundles: guard.bundles.clone(),
            runs: guard.runs.clone(),
            seats: guard.seats.clone(),
            instances: guard.instances.clone(),
            steps: guard.steps.clone(),
            cycles: guard.cycles.clone(),
            checkpoints: guard.checkpoints.clone(),
            messages: guard.messages.clone(),
            transcripts: guard.transcripts.clone(),
            artifacts: guard.artifacts.clone(),
            records: guard.records.clone(),
            traces: guard.traces.clone(),
            memories_hot: guard.memories_hot.clone(),
            memories_cold: guard.memories_cold.clone(),
            schedules: guard.schedules.clone(),
            eval_datasets: guard.eval_datasets.clone(),
            eval_dataset_items: guard.eval_dataset_items.clone(),
            eval_dataset_item_versions: guard.eval_dataset_item_versions.clone(),
            eval_runs: guard.eval_runs.clone(),
            eval_results: guard.eval_results.clone(),
            eval_targets: guard.eval_targets.clone(),
            eval_flags: guard.eval_flags.clone(),
            score_configs: guard.score_configs.clone(),
            scores: guard.scores.clone(),
            scores_by_trace: guard.scores_by_trace.clone(),
            scores_by_run: guard.scores_by_run.clone(),
            eval_templates: guard.eval_templates.clone(),
            eval_job_configs: guard.eval_job_configs.clone(),
            eval_job_executions: guard.eval_job_executions.clone(),
            annotation_queues: guard.annotation_queues.clone(),
            annotation_queue_items: guard.annotation_queue_items.clone(),
            work_queues: guard.work_queues.clone(),
            work_queue_jobs: guard.work_queue_jobs.clone(),
            work_queue_idempotency: guard.work_queue_idempotency.clone(),
            vault_secrets: guard.vault_secrets.clone(),
            api_adapters: guard.api_adapters.clone(),
            native_loops: guard.native_loops.clone(),
            native_loop_runs: guard.native_loop_runs.clone(),
            adapter_cursors: guard.adapter_cursors.clone(),
            webhooks: guard.webhooks.clone(),
            webhook_replay_nonces: guard.webhook_replay_nonces.clone(),
            flow_specs: guard.flow_specs.clone(),
            agent_messages: guard.agent_messages.clone(),
            agent_messages_inbox: guard.agent_messages_inbox.clone(),
            agent_messages_by_corr: guard.agent_messages_by_corr.clone(),
            _guard: guard,
            data_dir,
        }
    }
}

fn bundle_key(bundle_id: &str, version: &str) -> String {
    format!("{bundle_id}\0{version}")
}

fn step_key(run_id: &str, step_id: &str, branch_id: &str) -> String {
    format!("{run_id}\0{step_id}\0{branch_id}")
}

fn cycle_key(run_id: &str, source_step_id: &str, trigger: &str, target_step_id: &str) -> String {
    format!("{run_id}\0{source_step_id}\0{trigger}\0{target_step_id}")
}

fn checkpoint_key(run_id: &str, seq: i64) -> String {
    format!("{run_id}\0{seq:020}")
}

fn transcript_key(seat_id: &str, seq: i64) -> String {
    format!("{seat_id}\0{seq:020}")
}

fn artifact_key(run_id: &str, relative_path: &str) -> String {
    format!("{run_id}\0{relative_path}")
}

fn decode_ks_all<T: for<'de> Deserialize<'de>>(ks: &Keyspace) -> Result<Vec<T>, StorageError> {
    let mut out = Vec::new();
    for guard in ks.iter() {
        let bytes = guard.value()?;
        if let Ok(item) = serde_json::from_slice::<T>(&bytes) {
            out.push(item);
        }
    }
    Ok(out)
}

fn decode_ks_prefix<T: for<'de> Deserialize<'de>>(
    ks: &Keyspace,
    prefix: &str,
) -> Result<Vec<T>, StorageError> {
    let mut out = Vec::new();
    for guard in ks.prefix(prefix) {
        let bytes = guard.value()?;
        if let Ok(item) = serde_json::from_slice::<T>(&bytes) {
            out.push(item);
        }
    }
    Ok(out)
}

impl Storage {
    /// Opens `<data_dir>/state/lattice.fjall` (pure-Rust embedded Fjall LSM-tree, zero C/SQLite
    /// dependencies, native concurrent multi-writer + MVCC snapshots, physically separate
    /// `memories_hot` and `memories_cold` keyspaces).
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let state_dir = data_dir.join("state");
        let runs_dir = data_dir.join("runs");
        fs::create_dir_all(&state_dir)?;
        fs::create_dir_all(&runs_dir)?;
        lattice_core::platform::set_private_dir_perms(&data_dir)?;
        lattice_core::platform::set_private_dir_perms(&state_dir)?;

        let db_dir = state_dir.join("lattice.fjall");
        let canon_key = fs::canonicalize(&state_dir)
            .unwrap_or_else(|_| state_dir.clone())
            .join("lattice.fjall");

        let registry = OPEN_STORES.get_or_init(|| Mutex::new(HashMap::new()));
        let mut reg = registry.lock().unwrap();
        reg.retain(|_, w| w.strong_count() > 0);
        if let Some(existing) = reg.get(&canon_key).and_then(Weak::upgrade) {
            return Ok(Self::from_guard(existing, data_dir));
        }

        let db = {
            let mut last_err = None;
            let mut opened = None;
            for attempt in 0..40 {
                match Database::builder(&db_dir)
                    .cache_size(16 * 1024 * 1024)
                    .open()
                {
                    Ok(db) => {
                        opened = Some(db);
                        break;
                    }
                    Err(fjall::Error::Locked) if attempt < 39 => {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    Err(e) => {
                        last_err = Some(e);
                        break;
                    }
                }
            }
            match opened {
                Some(db) => db,
                None => return Err(StorageError::Engine(last_err.unwrap_or(fjall::Error::Locked))),
            }
        };
        let _ = lattice_core::platform::set_private_dir_perms(&db_dir);

        let open_ks = |name: &str| db.keyspace(name, KeyspaceCreateOptions::default);
        let meta = open_ks("meta")?;
        let bundles = open_ks("agent_bundles")?;
        let runs = open_ks("bundle_runs")?;
        let seats = open_ks("seats")?;
        let instances = open_ks("agent_instances")?;
        let steps = open_ks("step_executions")?;
        let cycles = open_ks("step_cycle_counters")?;
        let checkpoints = open_ks("checkpoints")?;
        let messages = open_ks("durable_messages")?;
        let transcripts = open_ks("transcript_entries")?;
        let artifacts = open_ks("artifacts")?;
        let records = open_ks("approvals_and_escalations")?;
        let traces = open_ks("local_traces")?;
        let memories_hot = open_ks("memories_hot")?;
        let memories_cold = open_ks("memories_cold")?;
        let schedules = open_ks("cron_schedules")?;
        let eval_datasets = open_ks("eval_datasets")?;
        let eval_dataset_items = open_ks("eval_dataset_items")?;
        let eval_dataset_item_versions = open_ks("eval_dataset_item_versions")?;
        let eval_runs = open_ks("eval_runs")?;
        let eval_results = open_ks("eval_results")?;
        let eval_targets = open_ks("eval_targets")?;
        let eval_flags = open_ks("eval_flags")?;
        let score_configs = open_ks("score_configs")?;
        let scores = open_ks("scores")?;
        let scores_by_trace = open_ks("scores_by_trace")?;
        let scores_by_run = open_ks("scores_by_run")?;
        let eval_templates = open_ks("eval_templates")?;
        let eval_job_configs = open_ks("eval_job_configs")?;
        let eval_job_executions = open_ks("eval_job_executions")?;
        let annotation_queues = open_ks("annotation_queues")?;
        let annotation_queue_items = open_ks("annotation_queue_items")?;
        let work_queues = open_ks("work_queues")?;
        let work_queue_jobs = open_ks("work_queue_jobs")?;
        let work_queue_idempotency = open_ks("work_queue_idempotency")?;
        let vault_secrets = open_ks("vault_secrets")?;
        let api_adapters = open_ks("api_adapters")?;
        let native_loops = open_ks("native_loops")?;
        let native_loop_runs = open_ks("native_loop_runs")?;
        let adapter_cursors = open_ks("adapter_cursors")?;
        let webhooks = open_ks("webhooks")?;
        let webhook_replay_nonces = open_ks("webhook_replay_nonces")?;
        let flow_specs = open_ks("flow_specs")?;
        let agent_messages = open_ks("agent_messages")?;
        let agent_messages_inbox = open_ks("agent_messages_inbox")?;
        let agent_messages_by_corr = open_ks("agent_messages_by_corr")?;

        // Record schema version & engine provenance in `meta`
        let schema_key = "schema_version";
        let cur_ver: i64 = meta
            .get(schema_key)?
            .and_then(|b| std::str::from_utf8(&b).ok()?.parse::<i64>().ok())
            .unwrap_or(0);
        if cur_ver < STORAGE_SCHEMA_VERSION {
            let mut batch = db.batch();
            batch.insert(&meta, schema_key, STORAGE_SCHEMA_VERSION.to_string());
            batch.insert(&meta, "storage_engine", STORAGE_ENGINE_ID);
            batch.insert(&meta, "migrated_at", now_rfc3339());
            batch.commit()?;
        }

        let (seeded_pending_counts, seeded_active_sent_counts) =
            agent_msg_store::scan_active_msg_counts(&agent_messages, &agent_messages_inbox)
                .unwrap_or_default();
        let guard = Arc::new(StorageGuard {
            db,
            meta,
            bundles,
            runs,
            seats,
            instances,
            steps,
            cycles,
            checkpoints,
            messages,
            transcripts,
            artifacts,
            records,
            traces,
            memories_hot,
            memories_cold,
            schedules,
            eval_datasets,
            eval_dataset_items,
            eval_dataset_item_versions,
            eval_runs,
            eval_results,
            eval_targets,
            eval_flags,
            score_configs,
            scores,
            scores_by_trace,
            scores_by_run,
            eval_templates,
            eval_job_configs,
            eval_job_executions,
            annotation_queues,
            annotation_queue_items,
            work_queues,
            work_queue_jobs,
            work_queue_idempotency,
            vault_secrets,
            api_adapters,
            native_loops,
            native_loop_runs,
            adapter_cursors,
            webhooks,
            webhook_replay_nonces,
            flow_specs,
            agent_messages,
            agent_messages_inbox,
            agent_messages_by_corr,
            settings_cache: Mutex::new(None),
            unacked_outbox_count: AtomicI64::new(-1),
            pending_agent_msg_counts: Arc::new(std::sync::RwLock::new(seeded_pending_counts)),
            active_sent_agent_msg_counts: Arc::new(std::sync::RwLock::new(
                seeded_active_sent_counts,
            )),
        });
        reg.insert(canon_key, Arc::downgrade(&guard));

        Ok(Self::from_guard(guard, data_dir))
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("state").join("lattice.fjall")
    }

    /// Returns a concurrent multi-writer / MVCC snapshot handle to the same embedded Fjall DB.
    /// Multiple threads can read & write simultaneously without blocking on a global write lock.
    pub fn concurrent_handle(&self) -> Self {
        self.clone()
    }

    /// Returns a consistent MVCC point-in-time read snapshot of the embedded Fjall database.
    pub fn snapshot(&self) -> fjall::Snapshot {
        self.db.snapshot()
    }

    /// Syncs the Fjall WAL journal to disk and runs compaction on cold memory and trace tables.
    pub fn compact_and_checkpoint(&mut self) -> Result<Value, StorageError> {
        self.db.persist(PersistMode::SyncAll)?;
        if self.memories_cold.table_count() > 0 {
            let _ = self.memories_cold.major_compact();
        }
        if self.traces.table_count() > 0 {
            let _ = self.traces.major_compact();
        }
        Ok(json!({
            "engine": STORAGE_ENGINE_ID,
            "disk_space_bytes": self.db.disk_space().unwrap_or(0),
            "hot_disk_bytes": self.memories_hot.disk_space(),
            "cold_disk_bytes": self.memories_cold.disk_space(),
            "traces_disk_bytes": self.traces.disk_space(),
            "journal_count": self.db.journal_count(),
            "compactions_completed": self.db.compactions_completed(),
        }))
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Flushes Fjall to disk and writes a consistent JSON snapshot backup to `dest` (`0o600`).
    pub fn backup_to(&self, dest: &Path) -> Result<(), StorageError> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        self.db.persist(PersistMode::SyncAll)?;
        let snapshot_doc = json!({
            "engine": STORAGE_ENGINE_ID,
            "schema_version": STORAGE_SCHEMA_VERSION,
            "backed_up_at": now_rfc3339(),
            "bundles": decode_ks_all::<StoredBundle>(&self.bundles)?,
            "runs": decode_ks_all::<StoredRun>(&self.runs)?,
            "seats": decode_ks_all::<StoredSeat>(&self.seats)?,
            "schedules": schedule::list_schedules_ks(&self.schedules)?,
            "memories_hot": memory::list_memories_by_tier_ks(&self.memories_hot, &self.memories_cold, None, None, None, Some("hot"), usize::MAX)?,
            "memories_cold": memory::list_memories_by_tier_ks(&self.memories_hot, &self.memories_cold, None, None, None, Some("cold"), usize::MAX)?,
        });
        let bytes = serde_json::to_vec_pretty(&snapshot_doc)?;
        lattice_core::platform::write_private_atomic(dest, &bytes)?;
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

        let key = bundle_key(&bundle_id, &version);
        if self.bundles.contains_key(&key)? {
            return Err(StorageError::VersionImmutable(bundle_id, version));
        }

        let canonical_json = serde_json::to_string(canonical_doc)?;
        let digest = sha256_hex(canonical_json.as_bytes());
        let stored = StoredBundle {
            bundle_id: bundle_id.clone(),
            version: version.clone(),
            name: name.clone(),
            description: description.clone(),
            invocation_criteria: invocation_criteria.clone(),
            tags: tags.clone(),
            source_yaml: source_yaml.to_string(),
            canonical_doc: canonical_doc.clone(),
            content_sha256: digest,
            created_at: now_rfc3339(),
        };
        self.bundles.insert(key, serde_json::to_vec(&stored)?)?;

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
        let mut all = decode_ks_all::<StoredBundle>(&self.bundles)?;
        all.sort_by(|a, b| {
            a.bundle_id
                .cmp(&b.bundle_id)
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| b.version.cmp(&a.version))
        });
        Ok(all
            .into_iter()
            .map(|b| BundleSummary {
                bundle_id: b.bundle_id,
                version: b.version,
                name: b.name,
                description: b.description,
                invocation_criteria: b.invocation_criteria,
                tags: b.tags,
            })
            .collect())
    }

    fn get_stored_bundle(
        &self,
        bundle_id: &str,
        version: Option<&str>,
    ) -> Result<StoredBundle, StorageError> {
        if let Some(ver) = version {
            let key = bundle_key(bundle_id, ver);
            let bytes = self.bundles.get(key)?.ok_or_else(|| {
                StorageError::NotFound(format!("bundle '{bundle_id}' (version {:?})", version))
            })?;
            return Ok(serde_json::from_slice(&bytes)?);
        }
        let prefix = format!("{bundle_id}\0");
        let mut versions = decode_ks_prefix::<StoredBundle>(&self.bundles, &prefix)?;
        versions.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.version.cmp(&a.version))
        });
        versions.into_iter().next().ok_or_else(|| {
            StorageError::NotFound(format!("bundle '{bundle_id}' (version {:?})", version))
        })
    }

    pub fn get_bundle(
        &self,
        bundle_id: &str,
        version: Option<&str>,
    ) -> Result<(String, Value), StorageError> {
        let b = self.get_stored_bundle(bundle_id, version)?;
        Ok((b.version, b.canonical_doc))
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
        self.start_bundle_run_concurrent(
            bundle_id,
            version,
            inputs,
            parent_run_id,
            parent_step_id,
            None,
        )
    }

    /// Lock-free concurrent Fjall batch commit for `bundle.start` (zero `Mutex<Storage>` contention!).
    pub fn start_bundle_run_concurrent(
        &self,
        bundle_id: &str,
        version: Option<&str>,
        inputs: &Value,
        parent_run_id: Option<&str>,
        parent_step_id: Option<&str>,
        harness_override: Option<&str>,
    ) -> Result<(String, String), StorageError> {
        let (pinned_ver, doc) = self.get_bundle(bundle_id, version)?;
        let run_id = format!("run_{}", Uuid::now_v7().simple());
        let ts = now_rfc3339();
        let entry_step = doc["graph"]["entry"].as_str().unwrap_or_default().to_string();
        let steps_map = doc["graph"]["steps"]
            .as_object()
            .cloned()
            .unwrap_or_default();

        let coord_harness: Option<String> = harness_override
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
            .map(String::from)
            .or_else(|| {
                doc["escalation_policy"]["coordinator"]["harness"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
                    .map(String::from)
            })
            .or_else(|| {
                self.load_settings()
                    .ok()
                    .and_then(|s| {
                        s["orchestrator_harness"]
                            .as_str()
                            .map(str::trim)
                            .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("auto"))
                            .map(String::from)
                    })
            });
        let coord_seat_id = format!("{run_id}:coordinator");
        let repo_cwd = inputs.get("repo").and_then(|v| v.as_str()).map(String::from);

        let mut batch = self.db.batch();

        let run = StoredRun {
            run_id: run_id.clone(),
            bundle_id: bundle_id.to_string(),
            bundle_version: pinned_ver.clone(),
            parent_run_id: parent_run_id.map(String::from),
            parent_step_id: parent_step_id.map(String::from),
            status: "queued".to_string(),
            inputs: inputs.clone(),
            outputs: None,
            error: None,
            created_at: ts.clone(),
            started_at: None,
            ended_at: None,
            updated_at: ts.clone(),
        };
        batch.insert(&self.runs, &run_id, serde_json::to_vec(&run)?);

        let mut inserted_seats: HashSet<String> = HashSet::new();
        let coord_seat = StoredSeat {
            seat_id: coord_seat_id.clone(),
            run_id: run_id.clone(),
            role: "coordinator".to_string(),
            current_instance_id: None,
            current_harness: coord_harness,
            worktree_path: repo_cwd,
            status: "running".to_string(),
            display_status: None,
            created_at: ts.clone(),
            updated_at: ts.clone(),
        };
        batch.insert(&self.seats, &coord_seat_id, serde_json::to_vec(&coord_seat)?);
        inserted_seats.insert(coord_seat_id);

        let mut order_counter = 0u64;
        for (step_id, step) in &steps_map {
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
                let role = step["role"].as_str().unwrap_or("default").to_string();
                if inserted_seats.insert(sid.clone()) {
                    let seat = StoredSeat {
                        seat_id: sid.clone(),
                        run_id: run_id.clone(),
                        role,
                        current_instance_id: None,
                        current_harness: None,
                        worktree_path: None,
                        status: "idle".to_string(),
                        display_status: None,
                        created_at: ts.clone(),
                        updated_at: ts.clone(),
                    };
                    batch.insert(&self.seats, &sid, serde_json::to_vec(&seat)?);
                }
                Some(sid)
            } else {
                None
            };

            order_counter += 1;
            let se = StoredStepExecution {
                run_id: run_id.clone(),
                step_id: step_id.clone(),
                branch_id: String::new(),
                kind: kind.to_string(),
                status: status.to_string(),
                seat_id,
                worktree_path: None,
                child_run_id: None,
                attempt_count: 0,
                outputs: None,
                last_error: None,
                order: order_counter,
                started_at: None,
                ended_at: None,
                updated_at: ts.clone(),
            };
            batch.insert(
                &self.steps,
                step_key(&run_id, step_id, ""),
                serde_json::to_vec(&se)?,
            );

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
                        let role = br["role"].as_str().unwrap_or("default").to_string();
                        if inserted_seats.insert(sid.clone()) {
                            let seat = StoredSeat {
                                seat_id: sid.clone(),
                                run_id: run_id.clone(),
                                role,
                                current_instance_id: None,
                                current_harness: None,
                                worktree_path: None,
                                status: "idle".to_string(),
                                display_status: None,
                                created_at: ts.clone(),
                                updated_at: ts.clone(),
                            };
                            batch.insert(&self.seats, &sid, serde_json::to_vec(&seat)?);
                        }
                        Some(sid)
                    } else {
                        None
                    };
                    order_counter += 1;
                    let bse = StoredStepExecution {
                        run_id: run_id.clone(),
                        step_id: step_id.clone(),
                        branch_id: branch_id.clone(),
                        kind: bkind.to_string(),
                        status: "pending".to_string(),
                        seat_id: bseat,
                        worktree_path: None,
                        child_run_id: None,
                        attempt_count: 0,
                        outputs: None,
                        last_error: None,
                        order: order_counter,
                        started_at: None,
                        ended_at: None,
                        updated_at: ts.clone(),
                    };
                    batch.insert(
                        &self.steps,
                        step_key(&run_id, step_id, branch_id),
                        serde_json::to_vec(&bse)?,
                    );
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
                        let cc = StoredCycleCounter {
                            run_id: run_id.clone(),
                            source_step_id: step_id.clone(),
                            trigger: trigger.clone(),
                            target_step_id: target.to_string(),
                            iterations: 0,
                            max_iterations: max_it,
                            on_exhausted: on_ex.to_string(),
                            updated_at: ts.clone(),
                        };
                        batch.insert(
                            &self.cycles,
                            cycle_key(&run_id, step_id, trigger, target),
                            serde_json::to_vec(&cc)?,
                        );
                    }
                }
            }
        }

        // Atomic checkpoint seq=1 + initial outbox delegation message
        let chk = StoredCheckpoint {
            checkpoint_id: format!("chk_{}", Uuid::now_v7().simple()),
            run_id: run_id.clone(),
            seq: 1,
            current_step_id: Some(entry_step.clone()),
            run_status: "queued".to_string(),
            state: json!({ "entry_step": entry_step, "pinned_version": pinned_ver }),
            created_at: ts.clone(),
        };
        batch.insert(
            &self.checkpoints,
            checkpoint_key(&run_id, 1),
            serde_json::to_vec(&chk)?,
        );

        let entry_dest = steps_map
            .get(&entry_step)
            .and_then(|s| s.get("seat").and_then(|v| v.as_str()).or(Some(entry_step.as_str())))
            .map(|sk| format!("{run_id}:{sk}"))
            .unwrap_or_else(|| "$runtime".to_string());
        let msg_id = format!("msg_{}", Uuid::now_v7().simple());
        let msg = StoredMessage {
            message_id: msg_id.clone(),
            run_id: run_id.clone(),
            correlation_id: format!("corr_{}", Uuid::now_v7().simple()),
            source_seat_id: "$runtime".to_string(),
            destination_seat_id: entry_dest,
            msg_type: "delegation".to_string(),
            delivery_status: "queued".to_string(),
            idempotency_key: None,
            parts: json!([{
                "kind": "data",
                "schema": "lattice.delegation.v1",
                "data": { "step_id": entry_step, "inputs": inputs }
            }]),
            artifacts: json!([]),
            created_at: ts,
            acked_at: None,
        };
        batch.insert(&self.messages, msg_id, serde_json::to_vec(&msg)?);
        batch.commit()?;
        let _ = self._guard.unacked_outbox_count.try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |v| (v >= 0).then_some(v + 1),
        );

        Ok((run_id, pinned_ver))
    }

    fn get_stored_run(&self, run_id: &str) -> Result<StoredRun, StorageError> {
        let bytes = self
            .runs
            .get(run_id)?
            .ok_or_else(|| StorageError::NotFound(format!("run '{run_id}'")))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn get_run_summary(&self, run_id: &str) -> Result<Value, StorageError> {
        let r = self.get_stored_run(run_id)?;
        Ok(json!({
            "run_id": r.run_id,
            "bundle_id": r.bundle_id,
            "bundle_version": r.bundle_version,
            "status": r.status,
            "parent_run_id": r.parent_run_id,
            "inputs": r.inputs,
            "outputs": r.outputs,
        }))
    }

    /// Returns live Bundle Graph snapshot for `bundle.graph.get` (`AT-10`).
    pub fn get_bundle_graph(&self, run_id: &str) -> Result<BundleGraphSnapshot, StorageError> {
        let run = self.get_stored_run(run_id)?;
        let prefix = format!("{run_id}\0");

        let mut step_rows = decode_ks_prefix::<StoredStepExecution>(&self.steps, &prefix)?;
        step_rows.sort_by(|a, b| {
            a.step_id
                .cmp(&b.step_id)
                .then_with(|| a.branch_id.cmp(&b.branch_id))
        });
        let nodes: Vec<BundleGraphNode> = step_rows
            .into_iter()
            .map(|r| BundleGraphNode {
                step_id: r.step_id,
                branch_id: r.branch_id,
                kind: r.kind,
                status: r.status,
                seat_id: r.seat_id,
                child_run_id: r.child_run_id,
                attempt_count: r.attempt_count,
                live_activity: None,
            })
            .collect();

        let mut cycle_rows = decode_ks_prefix::<StoredCycleCounter>(&self.cycles, &prefix)?;
        cycle_rows.sort_by(|a, b| {
            a.source_step_id
                .cmp(&b.source_step_id)
                .then_with(|| a.trigger.cmp(&b.trigger))
        });
        let cycle_guards: Vec<BundleGraphCycleGuard> = cycle_rows
            .into_iter()
            .map(|c| BundleGraphCycleGuard {
                source_step_id: c.source_step_id,
                trigger: c.trigger,
                target_step_id: c.target_step_id,
                iterations: c.iterations,
                max_iterations: c.max_iterations,
                on_exhausted: c.on_exhausted,
            })
            .collect();

        let mut entry_step_id = String::new();
        let mut edges = Vec::new();
        if let Ok((_, doc)) = self.get_bundle(&run.bundle_id, Some(&run.bundle_version)) {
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
            bundle_id: run.bundle_id,
            bundle_version: run.bundle_version,
            run_status: run.status,
            entry_step_id,
            nodes,
            edges,
            cycle_guards,
        })
    }

    /// Self-cleans any orphaned `queued`/`running`/`waiting` bundle runs and their seats on
    /// daemon startup (since prior-process seat processes cannot survive a daemon restart),
    /// preventing stale zombie seats from lingering in the UI's Agents menu.
    pub fn reconcile_orphaned_runs_on_startup(&mut self) -> Result<usize, StorageError> {
        let all_runs = decode_ks_all::<StoredRun>(&self.runs)?;
        let pending_esc_runs: HashSet<String> = decode_ks_all::<StoredRecord>(&self.records)?
            .into_iter()
            .filter(|rec| rec.status == "pending")
            .map(|rec| rec.run_id)
            .collect();
        let orphaned: Vec<String> = all_runs
            .into_iter()
            .filter(|r| {
                matches!(r.status.as_str(), "queued" | "running")
                    && !pending_esc_runs.contains(&r.run_id)
            })
            .map(|r| r.run_id)
            .collect();
        let mut count = 0usize;
        for rid in orphaned {
            if let Ok(cancelled) = self.cancel_bundle_run(&rid) {
                count += cancelled.len();
            }
        }
        Ok(count)
    }

    /// Cancels a Bundle Run and cascades cancellation to all active child Bundle Runs (`ADR-0012`).
    pub fn cancel_bundle_run(&mut self, run_id: &str) -> Result<Vec<String>, StorageError> {
        let _ = self.get_stored_run(run_id)?;
        let ts = now_rfc3339();
        let all_runs = decode_ks_all::<StoredRun>(&self.runs)?;
        let all_records = decode_ks_all::<StoredRecord>(&self.records)?;

        let mut to_cancel = vec![run_id.to_string()];
        let mut cancelled = Vec::new();
        let mut batch = self.db.batch();

        while let Some(cur) = to_cancel.pop() {
            let Some(mut run) = all_runs.iter().find(|r| r.run_id == cur).cloned() else {
                continue;
            };
            for ch in all_runs.iter().filter(|r| {
                r.parent_run_id.as_deref() == Some(cur.as_str())
                    && matches!(r.status.as_str(), "queued" | "running" | "waiting")
            }) {
                to_cancel.push(ch.run_id.clone());
            }

            if matches!(run.status.as_str(), "queued" | "running" | "waiting") {
                run.status = "cancelled".to_string();
                run.ended_at = Some(ts.clone());
                run.updated_at = ts.clone();
                batch.insert(&self.runs, &cur, serde_json::to_vec(&run)?);
            }

            let prefix = format!("{cur}\0");
            for mut st in decode_ks_prefix::<StoredStepExecution>(&self.steps, &prefix)? {
                if matches!(
                    st.status.as_str(),
                    "pending" | "queued" | "running" | "waiting"
                ) {
                    st.status = "cancelled".to_string();
                    st.ended_at = Some(ts.clone());
                    st.updated_at = ts.clone();
                    batch.insert(
                        &self.steps,
                        step_key(&st.run_id, &st.step_id, &st.branch_id),
                        serde_json::to_vec(&st)?,
                    );
                }
            }

            for mut rec in all_records
                .iter()
                .filter(|r| r.run_id == cur && r.status == "pending")
                .cloned()
            {
                rec.status = "cancelled".to_string();
                rec.resolved_at = Some(ts.clone());
                batch.insert(&self.records, &rec.record_id, serde_json::to_vec(&rec)?);
            }

            // Transition every seat belonging to the cancelled run to terminal `"cancelled"`
            // so cancelled/orphaned seats never linger as `"running"` in `bundle.list` or `seat.list`.
            for mut seat in decode_ks_all::<StoredSeat>(&self.seats)?
                .into_iter()
                .filter(|s| s.run_id == cur)
            {
                if !matches!(seat.status.as_str(), "completed" | "failed" | "cancelled") {
                    seat.status = "cancelled".to_string();
                    seat.updated_at = ts.clone();
                    batch.insert(&self.seats, &seat.seat_id, serde_json::to_vec(&seat)?);
                }
            }

            cancelled.push(cur);
        }

        batch.commit()?;
        Ok(cancelled)
    }

    /// Atomically transitions any leftover non-terminal steps and seats of a finished Bundle Run
    /// to a terminal status (`completed`, `failed`, or `cancelled`) so expired/finished seats
    /// never remain active in `bundle.list` or `seat.list`. Returns all seat_ids of the run.
    pub fn finalize_terminal_run_seats(
        &mut self,
        run_id: &str,
        terminal_status: &str,
    ) -> Result<Vec<String>, StorageError> {
        let ts = now_rfc3339();
        let mut batch = self.db.batch();
        let prefix = format!("{run_id}\0");
        for mut st in decode_ks_prefix::<StoredStepExecution>(&self.steps, &prefix)? {
            if matches!(
                st.status.as_str(),
                "pending" | "queued" | "running" | "waiting" | "working"
            ) {
                st.status = match terminal_status {
                    "completed" => "skipped".to_string(),
                    "cancelled" => "cancelled".to_string(),
                    _ => "failed".to_string(),
                };
                st.ended_at = Some(ts.clone());
                st.updated_at = ts.clone();
                batch.insert(
                    &self.steps,
                    step_key(&st.run_id, &st.step_id, &st.branch_id),
                    serde_json::to_vec(&st)?,
                );
            }
        }
        let mut seat_ids = Vec::new();
        for mut seat in decode_ks_all::<StoredSeat>(&self.seats)?
            .into_iter()
            .filter(|s| s.run_id == run_id)
        {
            seat_ids.push(seat.seat_id.clone());
            if !matches!(
                seat.status.as_str(),
                "completed" | "failed" | "cancelled" | "crashed"
            ) {
                seat.status = terminal_status.to_string();
                seat.updated_at = ts.clone();
                batch.insert(&self.seats, &seat.seat_id, serde_json::to_vec(&seat)?);
            }
        }
        batch.commit()?;
        Ok(seat_ids)
    }

    /// Permanently deletes a Bundle Run and all nested child runs + dependent records.
    /// Returns `(deleted_run_ids, seat_ids)`.
    pub fn delete_bundle_run(
        &mut self,
        run_id: &str,
    ) -> Result<(Vec<String>, Vec<String>), StorageError> {
        let _ = self.get_stored_run(run_id)?;
        let all_runs = decode_ks_all::<StoredRun>(&self.runs)?;

        let mut ordered = Vec::new();
        let mut queue = VecDeque::from([run_id.to_string()]);
        while let Some(cur) = queue.pop_front() {
            ordered.push(cur.clone());
            for ch in all_runs
                .iter()
                .filter(|r| r.parent_run_id.as_deref() == Some(cur.as_str()))
            {
                if !ordered.contains(&ch.run_id) {
                    queue.push_back(ch.run_id.clone());
                }
            }
        }
        ordered.reverse();
        let target_set: HashSet<&str> = ordered.iter().map(String::as_str).collect();

        let mut batch = self.db.batch();
        let mut all_seats = Vec::new();
        let mut seat_set = HashSet::new();

        for seat in decode_ks_all::<StoredSeat>(&self.seats)? {
            if target_set.contains(seat.run_id.as_str()) {
                seat_set.insert(seat.seat_id.clone());
                all_seats.push(seat.seat_id.clone());
                batch.remove(&self.seats, &seat.seat_id);
            }
        }
        for inst in decode_ks_all::<StoredAgentInstance>(&self.instances)? {
            if seat_set.contains(&inst.seat_id) {
                batch.remove(&self.instances, &inst.instance_id);
            }
        }
        #[derive(Deserialize)]
        struct TraceRunKey {
            span_id: String,
            run_id: Option<String>,
        }
        for guard in self.traces.iter() {
            let bytes = guard.value()?;
            if let Ok(raw) = std::str::from_utf8(&bytes)
                && !target_set.iter().any(|rid| raw.contains(*rid))
            {
                continue;
            }
            if let Ok(tr) = serde_json::from_slice::<TraceRunKey>(&bytes)
                && tr.run_id.as_deref().is_some_and(|r| target_set.contains(r))
            {
                batch.remove(&self.traces, &tr.span_id);
            }
        }
        for rec in decode_ks_all::<StoredRecord>(&self.records)? {
            if target_set.contains(rec.run_id.as_str()) {
                batch.remove(&self.records, &rec.record_id);
            }
        }
        for msg in decode_ks_all::<StoredMessage>(&self.messages)? {
            if target_set.contains(msg.run_id.as_str()) {
                batch.remove(&self.messages, &msg.message_id);
            }
        }
        // Clear any parent step_executions pointing to a deleted child_run_id
        for mut st in decode_ks_all::<StoredStepExecution>(&self.steps)? {
            if target_set.contains(st.run_id.as_str()) {
                batch.remove(&self.steps, step_key(&st.run_id, &st.step_id, &st.branch_id));
            } else if st
                .child_run_id
                .as_deref()
                .is_some_and(|cr| target_set.contains(cr))
            {
                st.child_run_id = None;
                batch.insert(
                    &self.steps,
                    step_key(&st.run_id, &st.step_id, &st.branch_id),
                    serde_json::to_vec(&st)?,
                );
            }
        }
        for sid in &all_seats {
            let sp = format!("{sid}\0");
            for guard in self.transcripts.prefix(&sp) {
                batch.remove(&self.transcripts, guard.key()?);
            }
        }
        for rid in &ordered {
            let rp = format!("{rid}\0");
            for guard in self.artifacts.prefix(&rp) {
                batch.remove(&self.artifacts, guard.key()?);
            }
            for guard in self.checkpoints.prefix(&rp) {
                batch.remove(&self.checkpoints, guard.key()?);
            }
            for guard in self.cycles.prefix(&rp) {
                batch.remove(&self.cycles, guard.key()?);
            }
            batch.remove(&self.runs, rid);
        }
        batch.commit()?;
        self._guard.unacked_outbox_count.store(-1, Ordering::Release);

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
        let inst = StoredAgentInstance {
            instance_id: instance_id.clone(),
            seat_id: seat_id.to_string(),
            harness: harness.to_string(),
            seat_token_sha256: token_hash,
            native_session_id: None,
            status: "running".to_string(),
            token_revoked_at: None,
            started_at: ts.clone(),
            ended_at: None,
        };
        let mut batch = self.db.batch();
        batch.insert(&self.instances, &instance_id, serde_json::to_vec(&inst)?);
        if let Some(bytes) = self.seats.get(seat_id)? {
            let mut seat: StoredSeat = serde_json::from_slice(&bytes)?;
            seat.current_instance_id = Some(instance_id.clone());
            seat.current_harness = Some(harness.to_string());
            seat.status = "running".to_string();
            seat.updated_at = ts;
            batch.insert(&self.seats, seat_id, serde_json::to_vec(&seat)?);
        }
        batch.commit()?;
        Ok(instance_id)
    }

    pub fn verify_seat_token(
        &self,
        seat_id: &str,
        raw_seat_token: &str,
    ) -> Result<Option<String>, StorageError> {
        let token_hash = sha256_hex(raw_seat_token.as_bytes());
        let expected = token_hash.as_bytes();
        for inst in decode_ks_all::<StoredAgentInstance>(&self.instances)? {
            let actual = inst.seat_token_sha256.as_bytes();
            let mut diff = actual.len() ^ expected.len();
            for (a, b) in actual.iter().zip(expected.iter()) {
                diff |= (*a ^ *b) as usize;
            }
            if inst.seat_id == seat_id
                && diff == 0
                && inst.token_revoked_at.is_none()
                && matches!(inst.status.as_str(), "starting" | "running")
            {
                return Ok(Some(inst.instance_id));
            }
        }
        Ok(None)
    }

    pub fn is_seat_instance_active(&self, instance_id: &str) -> Result<bool, StorageError> {
        let Some(raw) = self.instances.get(instance_id)? else {
            return Ok(false);
        };
        let inst: StoredAgentInstance = serde_json::from_slice(&raw)?;
        Ok(inst.token_revoked_at.is_none()
            && matches!(inst.status.as_str(), "starting" | "running"))
    }
    pub fn record_message(&mut self, msg: &DurableMessage) -> Result<bool, StorageError> {
        if self.messages.contains_key(&msg.message_id)? {
            return Ok(true);
        }
        if let Some(ref ik) = msg.idempotency_key {
            for existing in decode_ks_all::<StoredMessage>(&self.messages)? {
                if existing.idempotency_key.as_deref() == Some(ik.as_str()) {
                    return Ok(true);
                }
            }
        }
        let stored = StoredMessage {
            message_id: msg.message_id.clone(),
            run_id: msg.run_id.clone(),
            correlation_id: msg.correlation_id.clone(),
            source_seat_id: msg.source_seat_id.clone(),
            destination_seat_id: msg.destination_seat_id.clone(),
            msg_type: msg.msg_type.as_str().to_string(),
            delivery_status: msg.delivery_status.as_str().to_string(),
            idempotency_key: msg.idempotency_key.clone(),
            parts: serde_json::to_value(&msg.parts)?,
            artifacts: serde_json::to_value(&msg.artifacts)?,
            created_at: msg.timestamp.clone(),
            acked_at: None,
        };
        self.messages
            .insert(&msg.message_id, serde_json::to_vec(&stored)?)?;
        let _ = self._guard.unacked_outbox_count.try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |v| (v >= 0).then_some(v + 1),
        );
        Ok(false)
    }

    pub fn poll_mailbox(&self, seat_id: &str) -> Result<Vec<Value>, StorageError> {
        let mut msgs: Vec<StoredMessage> = decode_ks_all::<StoredMessage>(&self.messages)?
            .into_iter()
            .filter(|m| m.destination_seat_id == seat_id && m.acked_at.is_none())
            .collect();
        msgs.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(msgs
            .into_iter()
            .map(|m| {
                json!({
                    "message_id": m.message_id,
                    "run_id": m.run_id,
                    "correlation_id": m.correlation_id,
                    "source_seat_id": m.source_seat_id,
                    "destination_seat_id": m.destination_seat_id,
                    "type": m.msg_type,
                    "delivery_status": m.delivery_status,
                    "parts": m.parts,
                    "artifacts": m.artifacts,
                    "timestamp": m.created_at,
                })
            })
            .collect())
    }

    pub fn ack_message(&mut self, seat_id: &str, message_id: &str) -> Result<bool, StorageError> {
        let Some(bytes) = self.messages.get(message_id)? else {
            return Ok(false);
        };
        let mut msg: StoredMessage = serde_json::from_slice(&bytes)?;
        if msg.destination_seat_id != seat_id || msg.acked_at.is_some() {
            return Ok(false);
        }
        msg.delivery_status = "acknowledged".to_string();
        msg.acked_at = Some(now_rfc3339());
        self.messages.insert(message_id, serde_json::to_vec(&msg)?)?;
        let _ = self._guard.unacked_outbox_count.try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |v| (v > 0).then_some(v - 1),
        );
        Ok(true)
    }

    pub fn recover_unacked_outbox_count(&self) -> Result<i64, StorageError> {
        let cached = self._guard.unacked_outbox_count.load(Ordering::Acquire);
        if cached >= 0 {
            return Ok(cached);
        }
        #[derive(Deserialize)]
        struct MsgAckOnly {
            acked_at: Option<String>,
        }
        let mut cnt: i64 = 0;
        for guard in self.messages.iter() {
            let bytes = guard.value()?;
            if let Ok(item) = serde_json::from_slice::<MsgAckOnly>(&bytes)
                && item.acked_at.is_none()
            {
                cnt += 1;
            }
        }
        self._guard
            .unacked_outbox_count
            .store(cnt, Ordering::Release);
        Ok(cnt)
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
        let prefix = format!("{seat_id}\0");
        let last_seq = self
            .transcripts
            .prefix(&prefix)
            .rev()
            .next()
            .and_then(|g| g.value().ok())
            .and_then(|b| serde_json::from_slice::<StoredTranscript>(&b).ok())
            .map(|t| t.seq)
            .unwrap_or(0);
        let next_seq = last_seq + 1;
        let entry = StoredTranscript {
            run_id: run_id.to_string(),
            seat_id: seat_id.to_string(),
            instance_id: instance_id.map(String::from),
            seq: next_seq,
            role: role.to_string(),
            content_text: content_text.to_string(),
            structured: structured.clone(),
            created_at: ts,
        };
        self.transcripts
            .insert(transcript_key(seat_id, next_seq), serde_json::to_vec(&entry)?)?;
        Ok(next_seq)
    }

    /// Always-on pure-Rust full-text keyword search over transcripts (`CON-10`, `AT-08`).
    pub fn search_transcripts(
        &self,
        query: &str,
        run_id: Option<&str>,
    ) -> Result<Vec<Value>, StorageError> {
        let trimmed = query.trim().to_ascii_lowercase();
        let tokens = memory::tokenize_keywords(&trimmed);
        let mut hits: Vec<StoredTranscript> = decode_ks_all::<StoredTranscript>(&self.transcripts)?
            .into_iter()
            .filter(|t| {
                if let Some(rid) = run_id
                    && t.run_id != rid
                {
                    return false;
                }
                if trimmed.is_empty() {
                    return true;
                }
                let text_l = t.content_text.to_ascii_lowercase();
                text_l.contains(&trimmed)
                    || (!tokens.is_empty() && tokens.iter().all(|tok| text_l.contains(tok)))
            })
            .collect();
        hits.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        hits.truncate(50);
        Ok(hits
            .into_iter()
            .map(|t| {
                json!({
                    "run_id": t.run_id,
                    "seat_id": t.seat_id,
                    "seq": t.seq,
                    "role": t.role,
                    "content_text": t.content_text,
                    "timestamp": t.created_at,
                })
            })
            .collect())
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
        if run_id.is_empty()
            || run_id.len() > 128
            || run_id == "."
            || run_id == ".."
            || !run_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || run_id.contains("..")
        {
            return Err(StorageError::InvalidInput(format!(
                "invalid run_id '{run_id}'"
            )));
        }
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(StorageError::InvalidArtifactName(name.to_string()));
        }
        let artifact_id = format!("art_{}", Uuid::now_v7().simple());
        let artifacts_dir = self.data_dir.join("runs").join(run_id).join("artifacts");
        let tmp_dir = artifacts_dir.join(".tmp");
        fs::create_dir_all(&tmp_dir)?;

        let tmp_path = tmp_dir.join(format!("{artifact_id}.tmp"));
        let final_path = artifacts_dir.join(name);
        {
            let mut f = lattice_core::platform::open_private_new(&tmp_path)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        #[cfg(windows)]
        {
            if fs::rename(&tmp_path, &final_path).is_err() {
                let _ = fs::remove_file(&final_path);
                fs::rename(&tmp_path, &final_path)?;
            }
        }
        #[cfg(not(windows))]
        fs::rename(&tmp_path, &final_path)?;

        let digest = sha256_hex(bytes);
        let size_bytes = bytes.len() as u64;
        let stored = StoredArtifact {
            artifact_id: artifact_id.clone(),
            run_id: run_id.to_string(),
            step_id: step_id.map(String::from),
            name: name.to_string(),
            relative_path: name.to_string(),
            mime_type: mime_type.to_string(),
            sha256: digest.clone(),
            size_bytes: size_bytes as i64,
            created_at: now_rfc3339(),
        };
        self.artifacts
            .insert(artifact_key(run_id, name), serde_json::to_vec(&stored)?)?;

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
        let mut all_runs = decode_ks_all::<StoredRun>(&self.runs)?;
        all_runs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        all_runs.truncate(limit.max(0) as usize);

        let bundle_names: HashMap<(String, String), String> =
            decode_ks_all::<StoredBundle>(&self.bundles)?
                .into_iter()
                .map(|b| ((b.bundle_id, b.version), b.name))
                .collect();

        let mut out = Vec::with_capacity(all_runs.len());
        for r in all_runs {
            let bundle_name = bundle_names
                .get(&(r.bundle_id.clone(), r.bundle_version.clone()))
                .cloned()
                .unwrap_or_else(|| r.bundle_id.clone());
            let task_summary = summarize_run_task_short(&r.inputs);
            let mut tasks: Vec<Value> = Vec::new();
            let mut interactive_seat_id: Option<String> = None;
            let mut interactive_step_id: Option<String> = None;

            let coord_sid = format!("{}:coordinator", r.run_id);
            if let Some(bytes) = self.seats.get(&coord_sid)?
                && let Ok(cseat) = serde_json::from_slice::<StoredSeat>(&bytes)
            {
                tasks.push(json!({
                    "step_id": "coordinator",
                    "branch_id": "",
                    "label": "★ coordinator",
                    "kind": "coordinator",
                    "status": cseat.status,
                    "seat_id": coord_sid,
                    "child_run_id": Value::Null,
                    "interactive": false,
                }));
            }

            let prefix = format!("{}\0", r.run_id);
            let mut step_rows: Vec<StoredStepExecution> =
                decode_ks_prefix::<StoredStepExecution>(&self.steps, &prefix)?
                    .into_iter()
                    .filter(|s| s.kind != "parallel")
                    .collect();
            step_rows.sort_by_key(|s| s.order);

            for s in step_rows {
                let interactive = s
                    .last_error
                    .as_ref()
                    .and_then(|v| v.get("interactive").and_then(|b| b.as_bool()))
                    .unwrap_or(false)
                    && s.status == "waiting";
                let label = if s.branch_id.is_empty() {
                    s.step_id.clone()
                } else {
                    s.branch_id.clone()
                };
                if interactive && interactive_seat_id.is_none() {
                    interactive_seat_id = s.seat_id.clone();
                    interactive_step_id = Some(s.step_id.clone());
                }
                tasks.push(json!({
                    "step_id": s.step_id,
                    "branch_id": s.branch_id,
                    "label": label,
                    "kind": s.kind,
                    "status": s.status,
                    "seat_id": s.seat_id,
                    "child_run_id": s.child_run_id,
                    "interactive": interactive,
                }));
            }

            out.push(json!({
                "run_id": r.run_id,
                "bundle_id": r.bundle_id,
                "bundle_name": bundle_name,
                "bundle_version": r.bundle_version,
                "parent_run_id": r.parent_run_id,
                "status": r.status,
                "task_summary": task_summary,
                "interactive": interactive_seat_id.is_some(),
                "interactive_seat_id": interactive_seat_id,
                "interactive_step_id": interactive_step_id,
                "created_at": r.created_at,
                "ended_at": r.ended_at,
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
        let b = self.get_stored_bundle(bundle_id, version)?;
        Ok((b.version, b.source_yaml))
    }

    pub fn update_run_status(
        &mut self,
        run_id: &str,
        status: &str,
        outputs: Option<&Value>,
        error: Option<&Value>,
    ) -> Result<(), StorageError> {
        let Some(bytes) = self.runs.get(run_id)? else {
            return Ok(());
        };
        let mut r: StoredRun = serde_json::from_slice(&bytes)?;
        let ts = now_rfc3339();
        r.status = status.to_string();
        r.updated_at = ts.clone();
        if status == "running" {
            if r.started_at.is_none() {
                r.started_at = Some(ts);
            }
        } else if matches!(status, "completed" | "failed" | "cancelled") {
            if let Some(o) = outputs {
                r.outputs = Some(o.clone());
            }
            if let Some(e) = error {
                r.error = Some(e.clone());
            }
            r.ended_at = Some(ts);
        }
        self.runs.insert(run_id, serde_json::to_vec(&r)?)?;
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
        let key = step_key(run_id, step_id, branch_id);
        let Some(bytes) = self.steps.get(&key)? else {
            return Ok(());
        };
        let mut s: StoredStepExecution = serde_json::from_slice(&bytes)?;
        let ts = now_rfc3339();
        s.status = status.to_string();
        if let Some(a) = attempt_count {
            s.attempt_count = a;
        }
        if let Some(w) = worktree_path {
            s.worktree_path = Some(w.to_string());
        }
        if let Some(c) = child_run_id {
            s.child_run_id = Some(c.to_string());
        }
        if let Some(o) = outputs {
            s.outputs = Some(o.clone());
        }
        if let Some(e) = error {
            s.last_error = Some(e.clone());
        }
        if status == "running" && s.started_at.is_none() {
            s.started_at = Some(ts.clone());
        }
        if matches!(status, "passed" | "rejected" | "failed" | "cancelled") {
            s.ended_at = Some(ts.clone());
        }
        s.updated_at = ts;
        self.steps.insert(key, serde_json::to_vec(&s)?)?;
        Ok(())
    }

    pub fn record_checkpoint(
        &mut self,
        run_id: &str,
        current_step_id: Option<&str>,
        run_status: &str,
        state: &Value,
    ) -> Result<i64, StorageError> {
        let prefix = format!("{run_id}\0");
        let last_seq = self
            .checkpoints
            .prefix(&prefix)
            .rev()
            .next()
            .and_then(|g| g.value().ok())
            .and_then(|b| serde_json::from_slice::<StoredCheckpoint>(&b).ok())
            .map(|c| c.seq)
            .unwrap_or(0);
        let next_seq = last_seq + 1;
        let chk = StoredCheckpoint {
            checkpoint_id: format!("chk_{}", Uuid::now_v7().simple()),
            run_id: run_id.to_string(),
            seq: next_seq,
            current_step_id: current_step_id.map(String::from),
            run_status: run_status.to_string(),
            state: state.clone(),
            created_at: now_rfc3339(),
        };
        self.checkpoints
            .insert(checkpoint_key(run_id, next_seq), serde_json::to_vec(&chk)?)?;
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
        let key = cycle_key(run_id, source_step_id, trigger, target_step_id);
        let bytes = self.cycles.get(&key)?.ok_or_else(|| {
            StorageError::NotFound(format!(
                "cycle counter '{run_id}:{source_step_id}:{trigger}->{target_step_id}'"
            ))
        })?;
        let mut cc: StoredCycleCounter = serde_json::from_slice(&bytes)?;
        cc.iterations += 1;
        cc.updated_at = now_rfc3339();
        self.cycles.insert(key, serde_json::to_vec(&cc)?)?;
        Ok((cc.iterations, cc.max_iterations, cc.on_exhausted))
    }

    pub fn list_seats(&self, run_id: &str) -> Result<Vec<Value>, StorageError> {
        let mut seats: Vec<StoredSeat> = decode_ks_all::<StoredSeat>(&self.seats)?
            .into_iter()
            .filter(|s| s.run_id == run_id)
            .collect();
        seats.sort_by(|a, b| a.seat_id.cmp(&b.seat_id));
        Ok(seats
            .into_iter()
            .map(|s| {
                json!({
                    "seat_id": s.seat_id,
                    "role": s.role,
                    "current_instance_id": s.current_instance_id,
                    "current_harness": s.current_harness,
                    "worktree_path": s.worktree_path,
                    "status": s.status,
                    "display_status": s.display_status,
                })
            })
            .collect())
    }

    pub fn get_seat(&self, seat_id: &str) -> Result<Value, StorageError> {
        let bytes = self
            .seats
            .get(seat_id)?
            .ok_or_else(|| StorageError::NotFound(format!("seat '{seat_id}'")))?;
        let s: StoredSeat = serde_json::from_slice(&bytes)?;
        Ok(json!({
            "seat_id": s.seat_id,
            "run_id": s.run_id,
            "role": s.role,
            "current_instance_id": s.current_instance_id,
            "current_harness": s.current_harness,
            "worktree_path": s.worktree_path,
            "status": s.status,
        }))
    }

    pub fn ensure_delegate_seat(
        &mut self,
        run_id: &str,
        seat_id: &str,
        role: &str,
        harness: &str,
        worktree_path: Option<&str>,
    ) -> Result<(), StorageError> {
        if self.seats.contains_key(seat_id)? {
            return Ok(());
        }
        let ts = now_rfc3339();
        let seat = StoredSeat {
            seat_id: seat_id.to_string(),
            run_id: run_id.to_string(),
            role: role.to_string(),
            current_instance_id: None,
            current_harness: Some(harness.to_string()),
            worktree_path: worktree_path.map(String::from),
            status: "running".to_string(),
            display_status: None,
            created_at: ts.clone(),
            updated_at: ts,
        };
        self.seats.insert(seat_id, serde_json::to_vec(&seat)?)?;
        Ok(())
    }

    pub fn update_seat_state(
        &mut self,
        seat_id: &str,
        status: &str,
        harness: Option<&str>,
        worktree_path: Option<&str>,
    ) -> Result<(), StorageError> {
        let Some(bytes) = self.seats.get(seat_id)? else {
            return Ok(());
        };
        let mut seat: StoredSeat = serde_json::from_slice(&bytes)?;
        seat.status = status.to_string();
        if let Some(h) = harness {
            seat.current_harness = Some(h.to_string());
        }
        if let Some(w) = worktree_path {
            seat.worktree_path = Some(w.to_string());
        }
        seat.updated_at = now_rfc3339();
        self.seats.insert(seat_id, serde_json::to_vec(&seat)?)?;
        Ok(())
    }

    pub fn update_instance_session(
        &mut self,
        instance_id: &str,
        native_session_id: Option<&str>,
        status: &str,
    ) -> Result<(), StorageError> {
        let Some(bytes) = self.instances.get(instance_id)? else {
            return Ok(());
        };
        let mut inst: StoredAgentInstance = serde_json::from_slice(&bytes)?;
        if let Some(sid) = native_session_id {
            inst.native_session_id = Some(sid.to_string());
        }
        inst.status = status.to_string();
        if matches!(status, "exited" | "crashed" | "terminated" | "swapped")
            && inst.ended_at.is_none()
        {
            inst.ended_at = Some(now_rfc3339());
        }
        self.instances
            .insert(instance_id, serde_json::to_vec(&inst)?)?;
        Ok(())
    }

    /// Atomically swaps the harness occupying a Seat, revoking the previous `seat_token` (`AT-04`).
    pub fn swap_seat_harness(
        &mut self,
        seat_id: &str,
        new_harness: &str,
        new_raw_token: &str,
    ) -> Result<(Option<String>, String), StorageError> {
        let bytes = self
            .seats
            .get(seat_id)?
            .ok_or_else(|| StorageError::NotFound(format!("seat '{seat_id}'")))?;
        let mut seat: StoredSeat = serde_json::from_slice(&bytes)?;
        let prev_harness = seat.current_harness.clone();
        let ts = now_rfc3339();
        let new_inst_id = format!("inst_{}", Uuid::now_v7().simple());
        let token_hash = sha256_hex(new_raw_token.as_bytes());

        let mut batch = self.db.batch();
        for mut inst in decode_ks_all::<StoredAgentInstance>(&self.instances)? {
            if inst.seat_id == seat_id && inst.token_revoked_at.is_none() {
                inst.status = "swapped".to_string();
                inst.token_revoked_at = Some(ts.clone());
                if inst.ended_at.is_none() {
                    inst.ended_at = Some(ts.clone());
                }
                batch.insert(&self.instances, &inst.instance_id, serde_json::to_vec(&inst)?);
            }
        }
        let new_inst = StoredAgentInstance {
            instance_id: new_inst_id.clone(),
            seat_id: seat_id.to_string(),
            harness: new_harness.to_string(),
            seat_token_sha256: token_hash,
            native_session_id: None,
            status: "running".to_string(),
            token_revoked_at: None,
            started_at: ts.clone(),
            ended_at: None,
        };
        batch.insert(&self.instances, &new_inst_id, serde_json::to_vec(&new_inst)?);

        seat.current_instance_id = Some(new_inst_id.clone());
        seat.current_harness = Some(new_harness.to_string());
        seat.status = "idle".to_string();
        seat.updated_at = ts;
        batch.insert(&self.seats, seat_id, serde_json::to_vec(&seat)?);
        batch.commit()?;

        Ok((prev_harness, new_inst_id))
    }

    pub fn list_seat_transcripts(&self, seat_id: &str) -> Result<Vec<Value>, StorageError> {
        let prefix = format!("{seat_id}\0");
        let mut rows = decode_ks_prefix::<StoredTranscript>(&self.transcripts, &prefix)?;
        rows.sort_by_key(|t| t.seq);
        Ok(rows
            .into_iter()
            .map(|t| {
                json!({
                    "seq": t.seq,
                    "role": t.role,
                    "content_text": t.content_text,
                    "structured": t.structured,
                    "timestamp": t.created_at,
                })
            })
            .collect())
    }

    pub fn list_artifacts(&self, run_id: &str) -> Result<Vec<Value>, StorageError> {
        let prefix = format!("{run_id}\0");
        let mut rows = decode_ks_prefix::<StoredArtifact>(&self.artifacts, &prefix)?;
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(rows
            .into_iter()
            .map(|a| {
                json!({
                    "artifact_id": a.artifact_id,
                    "step_id": a.step_id,
                    "name": a.name,
                    "relative_path": a.relative_path,
                    "mime_type": a.mime_type,
                    "sha256": a.sha256,
                    "size_bytes": a.size_bytes,
                    "created_at": a.created_at,
                })
            })
            .collect())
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
        let rec = StoredRecord {
            record_id: record_id.clone(),
            kind: kind.to_string(),
            run_id: run_id.to_string(),
            step_id: step_id.map(String::from),
            seat_id: seat_id.map(String::from),
            correlation_id: correlation_id.to_string(),
            target_scope: target_scope.to_string(),
            status: "pending".to_string(),
            prompt: prompt.clone(),
            resolution: None,
            created_at: now_rfc3339(),
            resolved_at: None,
        };
        self.records.insert(&record_id, serde_json::to_vec(&rec)?)?;
        Ok(record_id)
    }

    pub fn list_records(
        &self,
        kind: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<Value>, StorageError> {
        let mut recs: Vec<StoredRecord> = decode_ks_all::<StoredRecord>(&self.records)?
            .into_iter()
            .filter(|r| {
                kind.is_none_or(|k| r.kind == k) && status.is_none_or(|s| r.status == s)
            })
            .collect();
        recs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        recs.truncate(100);
        Ok(recs
            .into_iter()
            .map(|r| {
                json!({
                    "record_id": r.record_id,
                    "kind": r.kind,
                    "run_id": r.run_id,
                    "step_id": r.step_id,
                    "seat_id": r.seat_id,
                    "correlation_id": r.correlation_id,
                    "target_scope": r.target_scope,
                    "status": r.status,
                    "prompt": r.prompt,
                    "resolution": r.resolution,
                    "created_at": r.created_at,
                    "resolved_at": r.resolved_at,
                })
            })
            .collect())
    }

    pub fn resolve_record(
        &mut self,
        record_id: &str,
        new_status: &str,
        resolution: &Value,
    ) -> Result<Value, StorageError> {
        let bytes = self
            .records
            .get(record_id)?
            .ok_or_else(|| StorageError::NotFound(format!("pending record '{record_id}'")))?;
        let mut rec: StoredRecord = serde_json::from_slice(&bytes)?;
        if rec.status != "pending" {
            return Err(StorageError::NotFound(format!(
                "pending record '{record_id}'"
            )));
        }
        rec.status = new_status.to_string();
        rec.resolution = Some(resolution.clone());
        rec.resolved_at = Some(now_rfc3339());
        self.records.insert(record_id, serde_json::to_vec(&rec)?)?;
        Ok(json!({
            "record_id": rec.record_id,
            "kind": rec.kind,
            "run_id": rec.run_id,
            "step_id": rec.step_id,
            "seat_id": rec.seat_id,
            "correlation_id": rec.correlation_id,
            "prompt": rec.prompt,
            "status": new_status,
            "resolution": resolution,
        }))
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
        self.record_trace_span_with_id(
            None,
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
            attributes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_trace_span_with_id(
        &mut self,
        explicit_span_id: Option<&str>,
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
        let span_id = explicit_span_id
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("sp_{}", Uuid::now_v7().simple()));
        let ts = now_rfc3339();
        let bounded_attrs = cap_trace_attributes(attributes);
        let tr = StoredTrace {
            span_id: span_id.clone(),
            trace_id: trace_id.to_string(),
            parent_span_id: parent_span_id.map(String::from),
            bundle_id: bundle_id.map(String::from),
            bundle_version: bundle_version.map(String::from),
            run_id: run_id.map(String::from),
            seat_id: seat_id.map(String::from),
            agent: agent.map(String::from),
            correlation_id: correlation_id.map(String::from),
            kind: kind.to_string(),
            name: name.to_string(),
            status: status.to_string(),
            latency_ms,
            input_tokens,
            output_tokens,
            cost_usd,
            attributes: bounded_attrs,
            started_at: ts.clone(),
            ended_at: ts,
        };
        self.traces.insert(&span_id, serde_json::to_vec(&tr)?)?;
        Ok(span_id)
    }

    /// Marks an earlier in-flight parent span (e.g. `PreInvocation` or `PreToolUse`) as completed
    /// when its matching `PostInvocation` / `PostToolUse` finishes, updating `status`, `ended_at`,
    /// and `latency_ms` in Fjall so completed parents never remain stuck at `status = "running"`.
    pub fn complete_trace_span(
        &mut self,
        span_id: &str,
        status: &str,
        latency_ms: Option<i64>,
    ) -> Result<bool, StorageError> {
        let Some(bytes) = self.traces.get(span_id)? else {
            return Ok(false);
        };
        let mut tr: StoredTrace = serde_json::from_slice(&bytes)?;
        if tr.status != "running" && tr.latency_ms.is_some() {
            return Ok(false);
        }
        tr.status = status.to_string();
        tr.ended_at = now_rfc3339();
        if let Some(lat) = latency_ms {
            tr.latency_ms = Some(lat);
        }
        self.traces.insert(span_id, serde_json::to_vec(&tr)?)?;
        Ok(true)
    }

    pub fn list_traces(
        &self,
        run_id: Option<&str>,
        bundle_id: Option<&str>,
    ) -> Result<Vec<Value>, StorageError> {
        let (rows, _) = self.list_traces_filtered(
            run_id, bundle_id, None, None, None, None, None, None, 1000,
        )?;
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_traces_filtered(
        &self,
        run_id: Option<&str>,
        bundle_id: Option<&str>,
        harness: Option<&str>,
        seat_id: Option<&str>,
        trace_id: Option<&str>,
        kind: Option<&str>,
        status: Option<&str>,
        query: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Value>, usize), StorageError> {
        let harness_l = harness
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
            .map(|s| s.to_ascii_lowercase());
        let seat_filter = seat_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
        let query_l = query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());

        let cap = limit.clamp(1, 2000);
        let seat_bare = seat_filter.and_then(|s| {
            let tail = s.rsplit_once(':').map(|(_, rhs)| rhs).unwrap_or(s);
            let stripped = tail
                .strip_prefix("pane-")
                .or_else(|| tail.strip_prefix('p'))
                .filter(|rest| !rest.is_empty());
            Some(stripped.unwrap_or(tail))
        });
        // Stream keyspace one record at a time with raw-byte pre-filtering + bounded top-K
        // eviction so querying/polling never loads all 50,000+ StoredTrace JSON ASTs into RAM.
        let mut traces: Vec<StoredTrace> = Vec::with_capacity(cap.min(256));
        let mut total: usize = 0;
        let compact_threshold = cap.saturating_mul(2).max(64);
        for guard in self.traces.iter() {
            let bytes = guard.value()?;
            if let Ok(raw) = std::str::from_utf8(&bytes) {
                if let Some(r) = run_id
                    && !raw.contains(r)
                {
                    continue;
                }
                if let Some(b) = bundle_id
                    && !raw.contains(b)
                {
                    continue;
                }
                if let Some(tid) = trace_id
                    && !raw.contains(tid)
                {
                    continue;
                }
                if let Some(sid) = seat_filter
                    && !raw.contains(sid)
                    && !seat_bare.is_some_and(|b| !b.is_empty() && raw.contains(b))
                {
                    continue;
                }
            }
            let Ok(t) = serde_json::from_slice::<StoredTrace>(&bytes) else {
                continue;
            };
            if let Some(r) = run_id
                && t.run_id.as_deref() != Some(r)
            {
                continue;
            }
            if let Some(b) = bundle_id
                && t.bundle_id.as_deref() != Some(b)
            {
                continue;
            }
            if let Some(sid) = seat_filter
                && !seat_id_matches(t.seat_id.as_deref(), sid)
            {
                continue;
            }
            if let Some(tid) = trace_id
                && t.trace_id != tid
            {
                continue;
            }
            if let Some(k) = kind
                && !k.eq_ignore_ascii_case("all")
                && !t.kind.eq_ignore_ascii_case(k)
            {
                continue;
            }
            if let Some(st) = status
                && !st.eq_ignore_ascii_case("all")
                && !t.status.eq_ignore_ascii_case(st)
            {
                continue;
            }
            if let Some(ref hl) = harness_l {
                let derived = trace_harness_name(&t).to_ascii_lowercase();
                if derived != *hl {
                    continue;
                }
            }
            if let Some(ref q) = query_l {
                let hay = format!(
                    "{} {} {} {} {} {}",
                    t.name,
                    t.kind,
                    t.agent.as_deref().unwrap_or(""),
                    t.seat_id.as_deref().unwrap_or(""),
                    t.trace_id,
                    t.attributes
                )
                .to_ascii_lowercase();
                if !hay.contains(q) {
                    continue;
                }
            }
            total += 1;
            traces.push(t);
            if traces.len() >= compact_threshold {
                traces.sort_by(|a, b| b.started_at.cmp(&a.started_at));
                traces.truncate(cap);
            }
        }
        traces.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        traces.truncate(cap);
        let rows = traces
            .into_iter()
            .map(|t| {
                let h = trace_harness_name(&t);
                let model = t
                    .attributes
                    .get("gen_ai.request.model")
                    .or_else(|| t.attributes.get("model"))
                    .and_then(|v| v.as_str());
                let cache_read_tokens = t
                    .attributes
                    .get("cache_read_tokens")
                    .or_else(|| t.attributes.get("cached_input_tokens"))
                    .and_then(|v| v.as_i64());
                let prompt = t.attributes.get("prompt").and_then(|v| v.as_str());
                let output = t.attributes.get("output").and_then(|v| v.as_str());
                json!({
                    "span_id": t.span_id,
                    "trace_id": t.trace_id,
                    "parent_span_id": t.parent_span_id,
                    "bundle_id": t.bundle_id,
                    "bundle_version": t.bundle_version,
                    "run_id": t.run_id,
                    "seat_id": t.seat_id,
                    "agent": t.agent,
                    "harness": h,
                    "model": model,
                    "kind": t.kind,
                    "name": t.name,
                    "status": t.status,
                    "latency_ms": t.latency_ms,
                    "input_tokens": t.input_tokens,
                    "cache_read_tokens": cache_read_tokens,
                    "output_tokens": t.output_tokens,
                    "cost_usd": t.cost_usd,
                    "prompt": prompt,
                    "output": output,
                    "attributes": t.attributes,
                    "started_at": t.started_at,
                    "ended_at": t.ended_at,
                })
            })
            .collect();
        Ok((rows, total))
    }

    pub fn trace_stats(&self) -> Result<(usize, u64), StorageError> {
        Ok((self.traces.len()?, self.traces.disk_space()))
    }

    /// Aggressive trace roll-off: enforces `1..=7` day maximum retention AND `max_spans` hard cap,
    /// deleting expired/overflow spans in a `WriteBatch` and compacting Fjall's `local_traces`
    /// LSM tree immediately so high-volume agent traces never bloat disk.
    pub fn prune_old_traces(
        &mut self,
        retention_days: Option<u32>,
        max_spans: Option<usize>,
    ) -> Result<Value, StorageError> {
        let days = retention_days
            .unwrap_or_else(|| self.trace_retention_days())
            .clamp(1, MAX_TRACE_RETENTION_DAYS);
        let cap = max_spans
            .unwrap_or_else(|| self.trace_max_spans())
            .clamp(100, 100_000);
        let now_dt = UtcDateTime::now();
        let cutoff = now_dt
            .checked_add_days(-(days as i64))
            .unwrap_or(now_dt)
            .to_rfc3339();

        #[derive(Deserialize)]
        struct TracePruneMeta {
            span_id: String,
            started_at: String,
        }
        let mut kept: Vec<(String, String)> = Vec::new();
        let mut to_remove: Vec<String> = Vec::new();
        for guard in self.traces.iter() {
            let bytes = guard.value()?;
            let Ok(meta) = serde_json::from_slice::<TracePruneMeta>(&bytes) else {
                continue;
            };
            if meta.started_at <= cutoff {
                to_remove.push(meta.span_id);
            } else {
                kept.push((meta.started_at, meta.span_id));
            }
        }
        if kept.len() > cap {
            // Sort oldest first and evict overflow beyond hard `max_spans` ceiling
            kept.sort_by(|a, b| a.0.cmp(&b.0));
            let overflow = kept.len() - cap;
            for (_, sid) in kept.drain(0..overflow) {
                to_remove.push(sid);
            }
        }

        let pruned = to_remove.len();
        let mut compacted = false;
        if pruned > 0 {
            let mut batch = self.db.batch();
            for sid in to_remove {
                batch.remove(&self.traces, sid);
            }
            batch.commit()?;
            if self.traces.table_count() > 0 {
                let _ = self.traces.major_compact();
                compacted = true;
            }
        }
        let (remaining, disk_bytes) = self.trace_stats()?;
        Ok(json!({
            "pruned": pruned,
            "remaining": remaining,
            "retention_days": days,
            "max_retention_days": MAX_TRACE_RETENTION_DAYS,
            "max_spans": cap,
            "compacted": compacted,
            "disk_bytes": disk_bytes,
        }))
    }

    /// Purges every span from `self.traces`, compacts the keyspace, and returns
    /// `{ pruned, remaining: 0, compacted, disk_bytes, purged: true }`.
    pub fn purge_all_traces(&mut self) -> Result<Value, StorageError> {
        let keys: Vec<Vec<u8>> = self
            .traces
            .iter()
            .filter_map(|g| g.key().ok().map(|k| k.to_vec()))
            .collect();
        let pruned = keys.len();
        let mut compacted = false;
        if pruned > 0 {
            let mut batch = self.db.batch();
            for k in keys {
                batch.remove(&self.traces, k);
            }
            batch.commit()?;
            if self.traces.table_count() > 0 {
                let _ = self.traces.major_compact();
                compacted = true;
            }
        }
        let (remaining, disk_bytes) = self.trace_stats()?;
        Ok(json!({
            "pruned": pruned,
            "remaining": remaining,
            "compacted": compacted,
            "disk_bytes": disk_bytes,
            "purged": true,
        }))
    }

    pub fn get_step_executions_full(&self, run_id: &str) -> Result<Vec<Value>, StorageError> {
        let prefix = format!("{run_id}\0");
        let mut rows = decode_ks_prefix::<StoredStepExecution>(&self.steps, &prefix)?;
        rows.sort_by(|a, b| {
            a.step_id
                .cmp(&b.step_id)
                .then_with(|| a.branch_id.cmp(&b.branch_id))
        });
        Ok(rows
            .into_iter()
            .map(|r| {
                json!({
                    "step_id": r.step_id,
                    "branch_id": r.branch_id,
                    "kind": r.kind,
                    "status": r.status,
                    "seat_id": r.seat_id,
                    "worktree_path": r.worktree_path,
                    "child_run_id": r.child_run_id,
                    "attempt_count": r.attempt_count,
                    "outputs": r.outputs,
                    "last_error": r.last_error,
                })
            })
            .collect())
    }

    pub fn get_latest_native_session(&self, seat_id: &str) -> Result<Option<String>, StorageError> {
        let mut insts: Vec<StoredAgentInstance> =
            decode_ks_all::<StoredAgentInstance>(&self.instances)?
                .into_iter()
                .filter(|i| i.seat_id == seat_id && i.native_session_id.is_some())
                .collect();
        insts.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        Ok(insts.into_iter().next().and_then(|i| i.native_session_id))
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
        let mut b = self.get_stored_bundle(bundle_id, version)?;
        b.name = trimmed.to_string();
        let key = bundle_key(&b.bundle_id, &b.version);
        self.bundles.insert(key, serde_json::to_vec(&b)?)?;
        Ok(BundleSummary {
            bundle_id: b.bundle_id,
            version: b.version,
            name: b.name,
            description: b.description,
            invocation_criteria: b.invocation_criteria,
            tags: b.tags,
        })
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
            let key = bundle_key(bundle_id, v);
            if !self.bundles.contains_key(&key)? {
                return Err(StorageError::NotFound(format!("bundle '{bundle_id}@{v}'")));
            }
            vec![v.to_string()]
        } else {
            let prefix = format!("{bundle_id}\0");
            let list: Vec<String> = decode_ks_prefix::<StoredBundle>(&self.bundles, &prefix)?
                .into_iter()
                .map(|b| b.version)
                .collect();
            if list.is_empty() {
                return Err(StorageError::NotFound(format!("bundle '{bundle_id}'")));
            }
            list
        };

        let all_runs = decode_ks_all::<StoredRun>(&self.runs)?;
        let mut deleted_runs = Vec::new();
        for ver in &versions {
            let run_ids: Vec<String> = all_runs
                .iter()
                .filter(|r| r.bundle_id == bundle_id && r.bundle_version == *ver)
                .map(|r| r.run_id.clone())
                .collect();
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
            self.bundles.remove(bundle_key(bundle_id, ver))?;
            deleted_bundles.push(format!("{bundle_id}@{ver}"));
        }

        let prefix = format!("{bundle_id}\0");
        let remaining = self.bundles.prefix(&prefix).count();
        if remaining == 0 && self.get_default_bundle()?.as_deref() == Some(bundle_id) {
            let _ = self.save_settings(&json!({ "default_bundle": Value::Null }));
        }

        Ok((deleted_bundles, deleted_runs))
    }

    /// Removes all registered Agent Bundles from the local catalog.
    pub fn clear_all_bundles(
        &mut self,
        force: bool,
    ) -> Result<(Vec<String>, Vec<String>), StorageError> {
        let mut ids: Vec<String> = decode_ks_all::<StoredBundle>(&self.bundles)?
            .into_iter()
            .map(|b| b.bundle_id)
            .collect();
        ids.sort();
        ids.dedup();

        if !force {
            let run_count = self.runs.len()?;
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
        let path = self.data_dir.join("settings.json");
        let stamp = settings_file_stamp(&path);
        if let Some(ref cached) = *self._guard.settings_cache.lock().unwrap()
            && cached.stamp == stamp
        {
            return Ok(cached.value.clone());
        }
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
            "memory_hot_to_cold_days": DEFAULT_HOT_TO_COLD_DAYS,
            "memory_cold_rolloff_days": DEFAULT_COLD_ROLLOFF_DAYS,
            "hotwash_enabled": false,
            "hotwash_harness": "",
            "hotwash_model": "auto",
            "trace_retention_days": DEFAULT_TRACE_RETENTION_DAYS,
            "trace_max_spans": DEFAULT_TRACE_MAX_SPANS,
            "otlp_ingest_enabled": true,
            "otlp_ingest_port": DEFAULT_OTLP_INGEST_PORT,
            "otlp_export_enabled": false,
            "otlp_export_preset": "none",
            "otlp_export_endpoint": "",
            "otlp_export_headers": "",
            "cron_scheduler_enabled": false,
            "endpoints": [],
            "harness_profiles": default_builtin_harness_profiles(),
        });
        if stamp.exists {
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
        *self._guard.settings_cache.lock().unwrap() = Some(CachedSettings {
            stamp,
            value: defaults.clone(),
        });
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
        if ep.id.is_empty()
            || ep.id.len() > 64
            || !ep
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(StorageError::Conflict(
                "endpoint id must be 1..64 ASCII alphanumeric, '-', or '_' characters".into(),
            ));
        }
        if !(ep.base_url.starts_with("https://") || ep.base_url.starts_with("http://"))
            || ep.base_url.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(StorageError::Conflict(
                "endpoint base_url must start with http:// or https:// and contain no whitespace/control chars".into(),
            ));
        }
        if let Some(ref key_env) = ep.api_key_env {
            let trimmed = key_env.trim();
            if !trimmed.is_empty() {
                let valid_ident = trimmed
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| {
                        if i == 0 {
                            b.is_ascii_uppercase() || b == b'_'
                        } else {
                            b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'
                        }
                    });
                let forbidden = trimmed.starts_with("LATTICE_")
                    || trimmed.starts_with("LD_")
                    || trimmed.starts_with("DYLD_")
                    || matches!(trimmed, "PATH" | "HOME" | "SHELL" | "USER");
                if !valid_ident || forbidden {
                    return Err(StorageError::Conflict(format!(
                        "invalid or forbidden api_key_env '{trimmed}'"
                    )));
                }
            }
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
        if profile.name.is_empty()
            || profile.name == "default"
            || profile.name.len() > 96
            || !profile
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
        {
            return Err(StorageError::Conflict(
                "harness profile name must be 1..96 ASCII [A-Za-z0-9._:-] characters and cannot be 'default'".into(),
            ));
        }
        if let Some(ref np) = profile.native_profile {
            let trimmed = np.trim();
            if !trimmed.is_empty()
                && (trimmed.len() > 96
                    || trimmed.starts_with('-')
                    || trimmed.contains("..")
                    || !trimmed
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
            {
                return Err(StorageError::Conflict(
                    "native_profile must contain only ASCII [A-Za-z0-9._-] without leading '-' or '..'".into(),
                ));
            }
        }
        if let Some(ref m) = profile.model {
            let trimmed = m.trim();
            if !trimmed.is_empty()
                && (trimmed.len() > 160
                    || trimmed.starts_with('-')
                    || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f))
            {
                return Err(StorageError::Conflict(
                    "model must be <= 160 printable chars and cannot start with '-'".into(),
                ));
            }
        }
        if profile.extra_args.len() > 32 {
            return Err(StorageError::Conflict(
                "extra_args cannot exceed 32 entries".into(),
            ));
        }
        for arg in &profile.extra_args {
            if arg.is_empty()
                || arg == "--"
                || arg.len() > 256
                || arg.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Err(StorageError::Conflict(
                    "extra_args entries must be non-empty, <= 256 printable chars, and cannot be '--'".into(),
                ));
            }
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
                if k == MESH_POLICY_STORAGE_KEY || k == "mesh_policy" {
                    continue;
                }
                cur_map.insert(k.clone(), v.clone());
            }
        }
        let path = self.data_dir.join("settings.json");
        let bytes = serde_json::to_vec_pretty(&current)?;
        lattice_core::platform::write_private_atomic(&path, &bytes)?;
        *self._guard.settings_cache.lock().unwrap() = None;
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

    pub fn memory_hot_to_cold_days(&self) -> u32 {
        self.load_settings()
            .ok()
            .and_then(|s| s["memory_hot_to_cold_days"].as_u64())
            .unwrap_or(DEFAULT_HOT_TO_COLD_DAYS as u64) as u32
    }

    pub fn memory_cold_rolloff_days(&self) -> u32 {
        self.load_settings()
            .ok()
            .and_then(|s| s["memory_cold_rolloff_days"].as_u64())
            .unwrap_or(DEFAULT_COLD_ROLLOFF_DAYS as u64) as u32
    }

    pub fn hotwash_enabled(&self) -> bool {
        self.load_settings()
            .ok()
            .and_then(|s| s["hotwash_enabled"].as_bool())
            .unwrap_or(false)
    }

    /// Configured Hotwash harness (`""` when unset, `"auto"` to pick an installed harness, or an explicit harness name).
    pub fn hotwash_harness(&self) -> String {
        self.load_settings()
            .ok()
            .and_then(|s| {
                s["hotwash_harness"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(String::from)
            })
            .unwrap_or_default()
    }

    /// True only when Hotwash is explicitly enabled AND a harness (`auto` or named) is configured.
    pub fn hotwash_active(&self) -> bool {
        self.hotwash_enabled() && !self.hotwash_harness().is_empty()
    }

    pub fn hotwash_model(&self) -> String {
        self.load_settings()
            .ok()
            .and_then(|s| {
                s["hotwash_model"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(String::from)
            })
            .unwrap_or_else(|| "auto".to_string())
    }

    pub fn trace_retention_days(&self) -> u32 {
        self.load_settings()
            .ok()
            .and_then(|s| s["trace_retention_days"].as_u64())
            .map(|v| (v as u32).clamp(1, MAX_TRACE_RETENTION_DAYS))
            .unwrap_or(DEFAULT_TRACE_RETENTION_DAYS)
    }

    pub fn trace_max_spans(&self) -> usize {
        self.load_settings()
            .ok()
            .and_then(|s| s["trace_max_spans"].as_u64())
            .map(|v| (v as usize).clamp(500, 100_000))
            .unwrap_or(DEFAULT_TRACE_MAX_SPANS)
    }

    pub fn otlp_ingest_enabled(&self) -> bool {
        self.load_settings()
            .ok()
            .and_then(|s| s["otlp_ingest_enabled"].as_bool())
            .unwrap_or(true)
    }

    pub fn otlp_ingest_port(&self) -> u16 {
        self.load_settings()
            .ok()
            .and_then(|s| s["otlp_ingest_port"].as_u64())
            .map(|v| v.clamp(1024, 65535) as u16)
            .unwrap_or(DEFAULT_OTLP_INGEST_PORT)
    }

    pub fn otlp_export_enabled(&self) -> bool {
        self.load_settings()
            .ok()
            .and_then(|s| s["otlp_export_enabled"].as_bool())
            .unwrap_or(false)
    }

    pub fn otlp_export_preset(&self) -> String {
        self.load_settings()
            .ok()
            .and_then(|s| s["otlp_export_preset"].as_str().map(String::from))
            .unwrap_or_else(|| "none".to_string())
    }

    pub fn otlp_export_endpoint(&self) -> String {
        self.load_settings()
            .ok()
            .and_then(|s| {
                s["otlp_export_endpoint"]
                    .as_str()
                    .map(str::trim)
                    .map(String::from)
            })
            .unwrap_or_default()
    }

    pub fn otlp_export_headers(&self) -> String {
        self.load_settings()
            .ok()
            .and_then(|s| {
                s["otlp_export_headers"]
                    .as_str()
                    .map(str::trim)
                    .map(String::from)
            })
            .unwrap_or_default()
    }

    pub fn list_memories_by_tier(
        &self,
        scope: Option<&str>,
        scope_key: Option<&str>,
        kind: Option<&str>,
        tier: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, StorageError> {
        memory::list_memories_by_tier_ks(
            &self.memories_hot,
            &self.memories_cold,
            scope,
            scope_key,
            kind,
            tier,
            limit,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_memories_tiered(
        &mut self,
        query: &str,
        scope: Option<&str>,
        scope_key: Option<&str>,
        kind: Option<&str>,
        tier_filter: Option<&str>,
        allow_cold_fallback: bool,
        query_embedding: Option<&[f32]>,
        limit: usize,
    ) -> Result<MemorySearchOutcome, StorageError> {
        memory::search_memories_tiered_ks(
            &self.db,
            &self.memories_hot,
            &self.memories_cold,
            query,
            scope,
            scope_key,
            kind,
            tier_filter,
            allow_cold_fallback,
            query_embedding,
            limit,
        )
    }

    pub fn maintain_memory_tiers(
        &mut self,
        hot_to_cold_days: Option<u32>,
        cold_rolloff_days: Option<u32>,
        batch_limit: usize,
    ) -> Result<MemoryMaintenanceReport, StorageError> {
        let hot_days = hot_to_cold_days.unwrap_or_else(|| self.memory_hot_to_cold_days());
        let cold_days = cold_rolloff_days.unwrap_or_else(|| self.memory_cold_rolloff_days());
        memory::maintain_memory_tiers_ks(
            &self.db,
            &self.memories_hot,
            &self.memories_cold,
            hot_days,
            cold_days,
            batch_limit,
        )
    }

    pub fn memory_tier_counts(&self) -> Result<(usize, usize), StorageError> {
        memory::memory_tier_counts_ks(&self.memories_hot, &self.memories_cold)
    }

    pub fn cron_scheduler_enabled(&self) -> bool {
        self.load_settings()
            .ok()
            .and_then(|s| s["cron_scheduler_enabled"].as_bool())
            .unwrap_or(false)
    }

    // ── Optional Cron Schedules (Stage 7) ───────────────────────────────────
    pub fn upsert_schedule(&mut self, input: CronScheduleInput) -> Result<CronSchedule, StorageError> {
        schedule::upsert_schedule_ks(&self.schedules, input)
    }

    pub fn get_schedule(&self, schedule_id: &str) -> Result<CronSchedule, StorageError> {
        schedule::get_schedule_ks(&self.schedules, schedule_id)
    }

    pub fn list_schedules(&self) -> Result<Vec<CronSchedule>, StorageError> {
        schedule::list_schedules_ks(&self.schedules)
    }

    pub fn set_schedule_enabled(
        &mut self,
        schedule_id: &str,
        enabled: bool,
    ) -> Result<CronSchedule, StorageError> {
        schedule::set_schedule_enabled_ks(&self.schedules, schedule_id, enabled)
    }

    pub fn delete_schedule(&mut self, schedule_id: &str) -> Result<bool, StorageError> {
        schedule::delete_schedule_ks(&self.schedules, schedule_id)
    }

    pub fn list_due_schedules(&self, now: UtcDateTime) -> Result<Vec<CronSchedule>, StorageError> {
        schedule::list_due_schedules_ks(&self.schedules, now)
    }

    pub fn mark_schedule_triggered(
        &mut self,
        schedule_id: &str,
        run_id: &str,
        now: UtcDateTime,
    ) -> Result<(), StorageError> {
        schedule::mark_schedule_triggered_ks(&self.schedules, schedule_id, run_id, now)
    }

    pub fn advance_schedule_next_run(
        &mut self,
        schedule_id: &str,
        now: UtcDateTime,
    ) -> Result<(), StorageError> {
        schedule::advance_schedule_next_run_ks(&self.schedules, schedule_id, now)
    }
}

impl MemoryStore for Storage {
    fn upsert_memory(&mut self, mut input: MemoryInput) -> Result<MemoryRecord, StorageError> {
        if input.retention_days.is_none() {
            input.retention_days = Some(self.memory_retention_days());
        }
        memory::upsert_memory_ks(&self.db, &self.memories_hot, &self.memories_cold, input)
    }

    fn list_memories(
        &self,
        scope: Option<&str>,
        scope_key: Option<&str>,
        kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MemoryRecord>, StorageError> {
        memory::list_memories_ks(
            &self.memories_hot,
            &self.memories_cold,
            scope,
            scope_key,
            kind,
            limit,
        )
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
        memory::search_memories_readonly_ks(
            &self.memories_hot,
            &self.memories_cold,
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
        memory::recall_for_step_ks(
            &self.db,
            &self.memories_hot,
            &self.memories_cold,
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
        memory::set_memory_pinned_ks(
            &self.db,
            &self.memories_hot,
            &self.memories_cold,
            memory_id,
            pinned,
        )
    }

    fn delete_memory(&mut self, memory_id: &str) -> Result<bool, StorageError> {
        memory::delete_memory_ks(&self.memories_hot, &self.memories_cold, memory_id)
    }

    fn prune_expired_memories(&mut self) -> Result<usize, StorageError> {
        memory::prune_expired_memories_ks(&self.db, &self.memories_hot, &self.memories_cold)
    }
}

impl Storage {
    pub fn eval_judge_config(&self) -> EvalJudgeConfig {
        let Ok(Some(bytes)) = self.records.get("eval_judge_config") else {
            return EvalJudgeConfig::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn save_eval_judge_config(&mut self, cfg: &EvalJudgeConfig) -> Result<(), StorageError> {
        self.records
            .insert("eval_judge_config", serde_json::to_vec(cfg)?)?;
        Ok(())
    }

    pub fn eval_judge_status_cached(&self) -> Option<EvalJudgeStatusSnapshot> {
        let Ok(Some(bytes)) = self.records.get("eval_judge_status") else {
            return None;
        };
        serde_json::from_slice(&bytes).ok()
    }

    pub fn save_eval_judge_status(
        &mut self,
        snap: &EvalJudgeStatusSnapshot,
    ) -> Result<(), StorageError> {
        self.records
            .insert("eval_judge_status", serde_json::to_vec(snap)?)?;
        Ok(())
    }

    pub fn create_eval_dataset(
        &mut self,
        input: &EvalDatasetCreateInput,
    ) -> Result<EvalDataset, StorageError> {
        eval_store::create_dataset(&self.eval_datasets, input)
    }

    pub fn get_eval_dataset(&self, dataset_id: &str) -> Result<EvalDataset, StorageError> {
        eval_store::get_dataset(&self.eval_datasets, dataset_id)
    }

    pub fn list_eval_datasets(&self) -> Result<Vec<EvalDataset>, StorageError> {
        eval_store::list_datasets(&self.eval_datasets)
    }

    pub fn local_machine_id(&self) -> String {
        if let Ok(mid) = std::env::var("LATTICE_MACHINE_ID")
            && !mid.trim().is_empty()
        {
            return mid.trim().to_string();
        }
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn gethostname(name: *mut std::ffi::c_char, len: usize) -> std::ffi::c_int;
            }
            let mut buf = [0u8; 256];
            let rc = unsafe { gethostname(buf.as_mut_ptr().cast::<std::ffi::c_char>(), buf.len()) };
            if rc == 0 {
                let nul_pos = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                if let Ok(s) = std::str::from_utf8(&buf[..nul_pos]) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
        #[cfg(not(unix))]
        if let Some(h) = lattice_core::system_hostname() {
            return h;
        }
        if let Ok(h) = std::fs::read_to_string("/etc/hostname")
            && !h.trim().is_empty()
        {
            return h.trim().to_string();
        }
        "local".to_string()
    }

    pub fn add_eval_dataset_items(
        &mut self,
        dataset_id: &str,
        items: &[EvalDatasetItemInput],
    ) -> Result<(EvalDataset, Vec<EvalDatasetItem>), StorageError> {
        let mid = self.local_machine_id();
        let (ds, created, _dupes) = eval_store::add_dataset_items_versioned(
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            dataset_id,
            items,
            true,
            &mid,
        )?;
        Ok((ds, created))
    }

    pub fn add_eval_dataset_items_dedup(
        &mut self,
        dataset_id: &str,
        items: &[EvalDatasetItemInput],
        dedupe: bool,
    ) -> Result<(EvalDataset, Vec<EvalDatasetItem>, usize), StorageError> {
        let mid = self.local_machine_id();
        eval_store::add_dataset_items_versioned(
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            dataset_id,
            items,
            dedupe,
            &mid,
        )
    }

    pub fn update_eval_dataset_item(
        &mut self,
        dataset_id: &str,
        item_id: &str,
        patch: &EvalDatasetItemUpdateInput,
    ) -> Result<EvalDatasetItem, StorageError> {
        eval_store::update_dataset_item(
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            dataset_id,
            item_id,
            patch,
        )
    }

    pub fn archive_eval_dataset_item(
        &mut self,
        dataset_id: &str,
        item_id: &str,
        archived: bool,
    ) -> Result<EvalDatasetItem, StorageError> {
        eval_store::archive_dataset_item(
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            dataset_id,
            item_id,
            archived,
        )
    }

    pub fn delete_eval_dataset_item(
        &mut self,
        dataset_id: &str,
        item_id: &str,
    ) -> Result<bool, StorageError> {
        eval_store::delete_dataset_item(
            &self.eval_datasets,
            &self.eval_dataset_items,
            dataset_id,
            item_id,
        )
    }

    pub fn list_eval_dataset_items(
        &self,
        dataset_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<EvalDatasetItem>, usize), StorageError> {
        eval_store::list_dataset_items_at_version(
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            dataset_id,
            None,
            false,
            offset,
            limit,
        )
    }

    pub fn list_eval_dataset_items_at_version(
        &self,
        dataset_id: &str,
        version: Option<u64>,
        include_archived: bool,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<EvalDatasetItem>, usize), StorageError> {
        eval_store::list_dataset_items_at_version(
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            dataset_id,
            version,
            include_archived,
            offset,
            limit,
        )
    }

    pub fn all_eval_dataset_items(
        &self,
        dataset_id: &str,
    ) -> Result<(EvalDataset, Vec<EvalDatasetItem>), StorageError> {
        eval_store::all_dataset_items_at_version(
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            dataset_id,
            None,
        )
    }

    pub fn all_eval_dataset_items_at_version(
        &self,
        dataset_id: &str,
        version: Option<u64>,
    ) -> Result<(EvalDataset, Vec<EvalDatasetItem>), StorageError> {
        eval_store::all_dataset_items_at_version(
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            dataset_id,
            version,
        )
    }

    pub fn delete_eval_dataset(&mut self, dataset_id: &str) -> Result<bool, StorageError> {
        eval_store::delete_dataset(
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            dataset_id,
        )
    }

    /// Snapshots canonical whole-trace `TraceEnvelope`s (local or merged multi-machine) into
    /// a persistent EvalDataset with default `(origin_machine_id, trace_id, span_id)` deduplication.
    #[allow(clippy::too_many_arguments)]
    pub fn import_trace_envelopes_into_eval_dataset(
        &mut self,
        envelopes: &[TraceEnvelope],
        dataset_id: Option<&str>,
        name: Option<&str>,
        description: Option<&str>,
        tags: Vec<String>,
        dedupe: bool,
    ) -> Result<(EvalDataset, usize, usize), StorageError> {
        let mut items = Vec::with_capacity(envelopes.len());
        for env in envelopes {
            items.push(EvalDatasetItemInput {
                input: env.root_input.clone(),
                check: None,
                expected_output: None,
                actual_output: env.final_output.clone(),
                reference_context: Some(format!(
                    "machine={} harness={} model={} tool_calls={} tool_errors={} latency_ms={} cost_usd={:.6}",
                    env.origin_machine_name,
                    env.harness,
                    env.model.as_deref().unwrap_or("unknown"),
                    env.tool_call_count,
                    env.tool_error_count,
                    env.total_latency_ms,
                    env.total_cost_usd
                )),
                origin_machine_id: Some(env.origin_machine_id.clone()),
                trace_id: Some(env.trace_id.clone()),
                span_id: if env.root_span_id.is_empty() {
                    None
                } else {
                    Some(env.root_span_id.clone())
                },
                trajectory: serde_json::to_value(env).ok(),
                harness: Some(env.harness.clone()),
                model: env.model.clone(),
                metadata: json!({
                    "origin_machine_id": env.origin_machine_id,
                    "origin_machine_name": env.origin_machine_name,
                    "seat_id": env.seat_id,
                    "status": env.status,
                    "tool_call_count": env.tool_call_count,
                    "tool_error_count": env.tool_error_count,
                    "total_latency_ms": env.total_latency_ms,
                    "total_input_tokens": env.total_input_tokens,
                    "total_output_tokens": env.total_output_tokens,
                    "total_cost_usd": env.total_cost_usd,
                    "started_at": env.started_at,
                    "ended_at": env.ended_at,
                }),
            });
        }
        let target_ds_id = if let Some(existing) = dataset_id.filter(|s| !s.trim().is_empty()) {
            existing.to_string()
        } else {
            let ds_name = name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| "Traces snapshot".to_string());
            let ds = self.create_eval_dataset(&EvalDatasetCreateInput {
                name: ds_name,
                description: description
                    .unwrap_or("Imported whole-trace envelopes from Lattice")
                    .to_string(),
                source: Some("traces".to_string()),
                tags,
                ..Default::default()
            })?;
            ds.dataset_id
        };
        let (ds, created, skipped_dupes) =
            self.add_eval_dataset_items_dedup(&target_ds_id, &items, dedupe)?;
        Ok((ds, created.len(), skipped_dupes))
    }

    /// Snapshots matching local captured traces grouped into canonical `TraceEnvelope`s
    /// (excluding internal `eval_judge` self-traces, deduplicated by `(origin_machine_id, trace_id, span_id)`).
    #[allow(clippy::too_many_arguments)]
    pub fn import_traces_into_eval_dataset(
        &mut self,
        dataset_id: Option<&str>,
        name: Option<&str>,
        description: Option<&str>,
        harness: Option<&str>,
        seat_id: Option<&str>,
        query: Option<&str>,
        limit: usize,
    ) -> Result<(EvalDataset, usize), StorageError> {
        let (rows, _) = self.list_traces_filtered(
            None,
            None,
            harness,
            seat_id,
            None,
            None,
            None,
            query,
            limit.clamp(1, 4000),
        )?;
        let mid = self.local_machine_id();
        let mut envelopes = eval_langfuse::reconstruct_trace_envelopes(&rows, &mid, &mid);
        envelopes.truncate(limit.clamp(1, 2000));
        let (ds, added, _skipped) = self.import_trace_envelopes_into_eval_dataset(
            &envelopes,
            dataset_id,
            name.or(harness),
            description,
            harness.map(|h| vec![h.to_string()]).unwrap_or_default(),
            true,
        )?;
        Ok((ds, added))
    }

    pub fn mark_interrupted_eval_runs(&mut self) -> Result<usize, StorageError> {
        eval_store::mark_interrupted_eval_runs(&self.eval_runs)
    }

    pub fn completed_eval_result_keys(
        &self,
        eval_run_id: &str,
    ) -> Result<std::collections::HashSet<(String, String)>, StorageError> {
        eval_store::completed_eval_result_keys(&self.eval_results, eval_run_id)
    }

    pub fn create_score_config(
        &mut self,
        input: &ScoreConfigInput,
    ) -> Result<ScoreConfig, StorageError> {
        eval_langfuse::create_score_config(&self.score_configs, input)
    }

    pub fn list_score_configs(
        &self,
        include_archived: bool,
    ) -> Result<Vec<ScoreConfig>, StorageError> {
        eval_langfuse::list_score_configs(&self.score_configs, include_archived)
    }

    pub fn archive_score_config(
        &mut self,
        config_id: &str,
        archived: bool,
    ) -> Result<ScoreConfig, StorageError> {
        eval_langfuse::archive_score_config(&self.score_configs, config_id, archived)
    }

    pub fn upsert_score(&mut self, input: &ScoreUpsertInput) -> Result<ScoreRecord, StorageError> {
        let mid = self.local_machine_id();
        eval_langfuse::upsert_score(
            &self.scores,
            &self.scores_by_trace,
            &self.scores_by_run,
            &self.score_configs,
            &mid,
            input,
        )
    }

    pub fn delete_score(&mut self, score_id: &str) -> Result<bool, StorageError> {
        eval_langfuse::delete_score(
            &self.scores,
            &self.scores_by_trace,
            &self.scores_by_run,
            score_id,
        )
    }

    pub fn list_scores(
        &self,
        filter: &ScoreFilter,
    ) -> Result<(Vec<ScoreRecord>, usize), StorageError> {
        eval_langfuse::list_scores(
            &self.scores,
            &self.scores_by_trace,
            &self.scores_by_run,
            filter,
        )
    }

    pub fn compute_score_stats(
        &self,
        filter: &ScoreFilter,
    ) -> Result<Vec<ScoreStatsEntry>, StorageError> {
        eval_langfuse::compute_score_stats(
            &self.scores,
            &self.scores_by_trace,
            &self.scores_by_run,
            filter,
        )
    }

    pub fn create_eval_template(
        &mut self,
        input: &EvalTemplateInput,
    ) -> Result<EvalTemplate, StorageError> {
        eval_langfuse::create_eval_template(&self.eval_templates, input)
    }

    pub fn get_eval_template(&self, template_id: &str) -> Result<EvalTemplate, StorageError> {
        eval_langfuse::get_eval_template(&self.eval_templates, template_id)
    }

    pub fn list_eval_templates(
        &self,
        name_filter: Option<&str>,
        kind_filter: Option<&str>,
    ) -> Result<Vec<EvalTemplate>, StorageError> {
        eval_langfuse::list_eval_templates(&self.eval_templates, name_filter, kind_filter)
    }

    pub fn upsert_eval_job(
        &mut self,
        input: &EvalJobConfigInput,
    ) -> Result<EvalJobConfig, StorageError> {
        eval_langfuse::upsert_eval_job(&self.eval_job_configs, &self.eval_templates, input)
    }

    pub fn get_eval_job(&self, job_id: &str) -> Result<EvalJobConfig, StorageError> {
        eval_langfuse::get_eval_job(&self.eval_job_configs, job_id)
    }

    pub fn list_eval_jobs(&self, active_only: bool) -> Result<Vec<EvalJobConfig>, StorageError> {
        eval_langfuse::list_eval_jobs(&self.eval_job_configs, active_only)
    }

    pub fn delete_eval_job(&mut self, job_id: &str) -> Result<bool, StorageError> {
        eval_langfuse::delete_eval_job(&self.eval_job_configs, job_id)
    }

    pub fn save_eval_job_execution(
        &mut self,
        exec: &EvalJobExecution,
    ) -> Result<(), StorageError> {
        eval_langfuse::save_eval_job_execution(&self.eval_job_executions, exec)
    }

    pub fn list_eval_job_executions(
        &self,
        job_id: Option<&str>,
        status_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EvalJobExecution>, StorageError> {
        eval_langfuse::list_eval_job_executions(
            &self.eval_job_executions,
            job_id,
            status_filter,
            limit,
        )
    }

    pub fn create_annotation_queue(
        &mut self,
        input: &AnnotationQueueInput,
    ) -> Result<AnnotationQueue, StorageError> {
        eval_langfuse::create_annotation_queue(&self.annotation_queues, input)
    }

    pub fn list_annotation_queues(&self) -> Result<Vec<AnnotationQueue>, StorageError> {
        eval_langfuse::list_annotation_queues(&self.annotation_queues)
    }

    pub fn enqueue_annotation_item(
        &mut self,
        queue_id: &str,
        object_type: &str,
        object_id: &str,
        origin_machine_id: Option<&str>,
        payload: Value,
        assigned_to: Option<&str>,
    ) -> Result<AnnotationQueueItem, StorageError> {
        let mid = origin_machine_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| self.local_machine_id());
        eval_langfuse::enqueue_annotation_item(
            &self.annotation_queues,
            &self.annotation_queue_items,
            queue_id,
            object_type,
            object_id,
            &mid,
            payload,
            assigned_to,
        )
    }

    pub fn list_annotation_queue_items(
        &self,
        queue_id: &str,
        status_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AnnotationQueueItem>, StorageError> {
        eval_langfuse::list_annotation_queue_items(
            &self.annotation_queues,
            &self.annotation_queue_items,
            queue_id,
            status_filter,
            limit,
        )
    }

    pub fn complete_annotation_item(
        &mut self,
        queue_id: &str,
        queue_item_id: &str,
        completed_by: Option<&str>,
        score_ids: Vec<String>,
        promoted_dataset_id: Option<String>,
    ) -> Result<AnnotationQueueItem, StorageError> {
        eval_langfuse::complete_annotation_item(
            &self.annotation_queues,
            &self.annotation_queue_items,
            queue_id,
            queue_item_id,
            completed_by,
            score_ids,
            promoted_dataset_id,
        )
    }

    pub fn save_eval_run(&mut self, run: &EvalRunRecord) -> Result<(), StorageError> {
        eval_store::save_eval_run(&self.eval_runs, run)
    }

    pub fn get_eval_run(&self, eval_run_id: &str) -> Result<EvalRunRecord, StorageError> {
        eval_store::get_eval_run(&self.eval_runs, eval_run_id)
    }

    pub fn list_eval_runs(
        &self,
        dataset_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EvalRunRecord>, StorageError> {
        eval_store::list_eval_runs(&self.eval_runs, dataset_id, limit)
    }

    pub fn record_eval_result(
        &mut self,
        result: &EvalResultRecord,
    ) -> Result<EvalRunRecord, StorageError> {
        eval_store::record_eval_result(&self.eval_runs, &self.eval_results, result)
    }

    pub fn list_eval_results(
        &self,
        eval_run_id: &str,
        decision_filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<EvalResultRecord>, usize), StorageError> {
        eval_store::list_eval_results(
            &self.eval_runs,
            &self.eval_results,
            eval_run_id,
            decision_filter,
            offset,
            limit,
        )
    }

    pub fn upsert_eval_target(
        &mut self,
        input: &EvalTargetInput,
    ) -> Result<EvalTarget, StorageError> {
        eval_store::upsert_eval_target(&self.eval_targets, input)
    }

    pub fn get_eval_target(&self, target_id: &str) -> Result<EvalTarget, StorageError> {
        eval_store::get_eval_target(&self.eval_targets, target_id)
    }

    pub fn list_eval_targets(&self, enabled_only: bool) -> Result<Vec<EvalTarget>, StorageError> {
        eval_store::list_eval_targets(&self.eval_targets, enabled_only)
    }

    pub fn set_eval_target_enabled(
        &mut self,
        target_id: &str,
        enabled: bool,
    ) -> Result<EvalTarget, StorageError> {
        eval_store::set_eval_target_enabled(&self.eval_targets, target_id, enabled)
    }

    pub fn delete_eval_target(&mut self, target_id: &str) -> Result<bool, StorageError> {
        eval_store::delete_eval_target(&self.eval_targets, target_id)
    }

    pub fn bump_eval_target_stats(
        &mut self,
        target_id: &str,
        passed: bool,
        flagged: bool,
        errored: bool,
    ) -> Result<EvalTarget, StorageError> {
        eval_store::bump_eval_target_stats(&self.eval_targets, target_id, passed, flagged, errored)
    }

    pub fn record_eval_flag(&mut self, flag: &EvalFlagRecord) -> Result<(), StorageError> {
        eval_store::record_eval_flag(&self.eval_flags, flag)
    }

    pub fn get_eval_flag(&self, flag_id: &str) -> Result<EvalFlagRecord, StorageError> {
        eval_store::get_eval_flag(&self.eval_flags, flag_id)
    }

    pub fn list_eval_flags(
        &self,
        source: Option<&str>,
        target_id: Option<&str>,
        eval_run_id: Option<&str>,
        acknowledged: Option<bool>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<EvalFlagRecord>, usize), StorageError> {
        eval_store::list_eval_flags(
            &self.eval_flags,
            source,
            target_id,
            eval_run_id,
            acknowledged,
            offset,
            limit,
        )
    }

    pub fn count_unacknowledged_eval_flags(&self) -> usize {
        eval_store::count_unacknowledged_flags(&self.eval_flags)
    }

    pub fn resolve_eval_flag(
        &mut self,
        flag_id: &str,
        acknowledged: bool,
        resolution_note: Option<&str>,
    ) -> Result<EvalFlagRecord, StorageError> {
        eval_store::resolve_eval_flag(&self.eval_flags, flag_id, acknowledged, resolution_note)
    }

    pub fn delete_eval_flag(&mut self, flag_id: &str) -> Result<bool, StorageError> {
        eval_store::delete_eval_flag(&self.eval_flags, flag_id)
    }

    pub fn export_eval_flags_to_dataset(
        &mut self,
        flag_ids: Option<&[String]>,
        target_id: Option<&str>,
        eval_run_id: Option<&str>,
        dataset_id: Option<&str>,
        dataset_name: Option<&str>,
    ) -> Result<(EvalDataset, usize), StorageError> {
        let mid = self.local_machine_id();
        eval_store::export_flags_to_dataset(
            &self.eval_flags,
            &self.eval_datasets,
            &self.eval_dataset_items,
            &self.eval_dataset_item_versions,
            &mid,
            flag_ids,
            target_id,
            eval_run_id,
            dataset_id,
            dataset_name,
        )
    }

    // ── Built-In Embedded Work Queue Service (Zero External Deps, Fjall-Backed) ──

    pub fn create_work_queue(
        &mut self,
        input: &WorkQueueCreateInput,
    ) -> Result<WorkQueueConfig, StorageError> {
        let mid = self.local_machine_id();
        queue_store::create_or_update_queue(&self.work_queues, &mid, input)
    }

    pub fn get_work_queue(&self, name: &str) -> Result<WorkQueueConfig, StorageError> {
        queue_store::get_queue(&self.work_queues, name)
    }

    pub fn list_work_queues(&self) -> Result<Vec<WorkQueueConfig>, StorageError> {
        queue_store::list_queues(&self.work_queues)
    }

    pub fn set_work_queue_paused(
        &mut self,
        name: &str,
        paused: bool,
    ) -> Result<WorkQueueConfig, StorageError> {
        queue_store::set_queue_paused(&self.work_queues, name, paused)
    }

    pub fn purge_work_queue(
        &mut self,
        name: &str,
        status_filter: Option<&str>,
    ) -> Result<usize, StorageError> {
        queue_store::purge_queue(
            &self.work_queues,
            &self.work_queue_jobs,
            &self.work_queue_idempotency,
            name,
            status_filter,
        )
    }

    pub fn delete_work_queue(&mut self, name: &str) -> Result<bool, StorageError> {
        queue_store::delete_queue(
            &self.work_queues,
            &self.work_queue_jobs,
            &self.work_queue_idempotency,
            name,
        )
    }

    pub fn push_work_queue_job(
        &mut self,
        input: &WorkQueuePushInput,
    ) -> Result<(WorkQueueJob, bool), StorageError> {
        self.push_work_queue_job_concurrent(input)
    }

    /// Lock-free concurrent Fjall WAL commit for `queue.push` (zero `Mutex<Storage>` contention!).
    pub fn push_work_queue_job_concurrent(
        &self,
        input: &WorkQueuePushInput,
    ) -> Result<(WorkQueueJob, bool), StorageError> {
        let mid = self.local_machine_id();
        queue_store::push_job(
            &self.db,
            &self.work_queues,
            &self.work_queue_jobs,
            &self.work_queue_idempotency,
            &mid,
            input,
        )
    }

    pub fn pull_work_queue_jobs(
        &mut self,
        queue: &str,
        limit: usize,
        worker_id: &str,
        worker_machine_id: Option<&str>,
        lease_ms: Option<u64>,
    ) -> Result<Vec<WorkQueueJob>, StorageError> {
        let mid = worker_machine_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| self.local_machine_id());
        queue_store::pull_jobs(
            &self.db,
            &self.work_queues,
            &self.work_queue_jobs,
            queue,
            limit,
            worker_id,
            &mid,
            lease_ms,
        )
    }

    pub fn heartbeat_work_queue_job(
        &mut self,
        queue_hint: Option<&str>,
        job_id: &str,
        worker_id: Option<&str>,
        extend_ms: Option<u64>,
    ) -> Result<WorkQueueJob, StorageError> {
        queue_store::heartbeat_job(
            &self.work_queues,
            &self.work_queue_jobs,
            queue_hint,
            job_id,
            worker_id,
            extend_ms,
        )
    }

    pub fn heartbeat_work_queue_job_with_token(
        &mut self,
        queue_hint: Option<&str>,
        job_id: &str,
        worker_id: Option<&str>,
        lease_token: Option<&str>,
        extend_ms: Option<u64>,
    ) -> Result<WorkQueueJob, StorageError> {
        queue_store::heartbeat_job_with_token(
            &self.work_queues,
            &self.work_queue_jobs,
            queue_hint,
            job_id,
            worker_id,
            lease_token,
            extend_ms,
        )
    }

    pub fn ack_work_queue_job(
        &mut self,
        queue_hint: Option<&str>,
        job_id: &str,
        worker_id: Option<&str>,
        result: Option<Value>,
    ) -> Result<WorkQueueJob, StorageError> {
        queue_store::ack_job(&self.work_queue_jobs, queue_hint, job_id, worker_id, result)
    }

    pub fn ack_work_queue_job_with_token(
        &mut self,
        queue_hint: Option<&str>,
        job_id: &str,
        worker_id: Option<&str>,
        lease_token: Option<&str>,
        result: Option<Value>,
    ) -> Result<WorkQueueJob, StorageError> {
        queue_store::ack_job_with_token(
            &self.work_queue_jobs,
            queue_hint,
            job_id,
            worker_id,
            lease_token,
            result,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn nack_work_queue_job(
        &mut self,
        queue_hint: Option<&str>,
        job_id: &str,
        worker_id: Option<&str>,
        error: Option<&str>,
        retry_delay_ms: Option<u64>,
        force_dead: bool,
    ) -> Result<WorkQueueJob, StorageError> {
        queue_store::nack_job(
            &self.db,
            &self.work_queues,
            &self.work_queue_jobs,
            queue_hint,
            job_id,
            worker_id,
            error,
            retry_delay_ms,
            force_dead,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn nack_work_queue_job_with_token(
        &mut self,
        queue_hint: Option<&str>,
        job_id: &str,
        worker_id: Option<&str>,
        lease_token: Option<&str>,
        error: Option<&str>,
        retry_delay_ms: Option<u64>,
        force_dead: bool,
    ) -> Result<WorkQueueJob, StorageError> {
        queue_store::nack_job_with_token(
            &self.db,
            &self.work_queues,
            &self.work_queue_jobs,
            queue_hint,
            job_id,
            worker_id,
            lease_token,
            error,
            retry_delay_ms,
            force_dead,
        )
    }

    pub fn get_work_queue_job(
        &self,
        queue_hint: Option<&str>,
        job_id: &str,
    ) -> Result<WorkQueueJob, StorageError> {
        queue_store::find_job(&self.work_queue_jobs, queue_hint, job_id)
    }

    pub fn list_work_queue_jobs(
        &self,
        queue: &str,
        status_filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<WorkQueueJob>, usize), StorageError> {
        queue_store::list_jobs(&self.work_queues, &self.work_queue_jobs, queue, status_filter, offset, limit)
    }

    pub fn replay_work_queue_dlq(
        &mut self,
        queue: &str,
        job_id_opt: Option<&str>,
    ) -> Result<usize, StorageError> {
        queue_store::replay_dlq(&self.work_queues, &self.work_queue_jobs, queue, job_id_opt)
    }

    pub fn reclaim_all_work_queue_leases(&mut self) -> Result<usize, StorageError> {
        queue_store::reclaim_all_expired_leases(&self.db, &self.work_queues, &self.work_queue_jobs)
    }

    pub fn maintain_work_queues(&mut self) -> Result<QueueMaintenanceReport, StorageError> {
        queue_store::maintain_work_queues(
            &self.db,
            &self.work_queues,
            &self.work_queue_jobs,
            &self.work_queue_idempotency,
        )
    }

    pub fn work_queue_stats(&self, queue: &str) -> Result<WorkQueueStats, StorageError> {
        queue_store::queue_stats(&self.work_queues, &self.work_queue_jobs, queue)
    }

    pub fn all_work_queues_stats(&self) -> Result<Vec<WorkQueueStats>, StorageError> {
        queue_store::all_queues_stats(&self.work_queues, &self.work_queue_jobs)
    }

    // ── Mesh RBAC Policy (Simple Local-Only Boolean Exposure Toggles) ──

    pub fn get_mesh_policy(&self) -> Result<MeshRbacPolicy, StorageError> {
        mesh_policy::load_mesh_policy_ks(&self.meta)
    }

    pub fn set_mesh_policy(&self, policy: &MeshRbacPolicy) -> Result<(), StorageError> {
        mesh_policy::save_mesh_policy_ks(&self.meta, policy)
    }

    pub fn reset_mesh_policy(&self) -> Result<MeshRbacPolicy, StorageError> {
        mesh_policy::reset_mesh_policy_ks(&self.meta)
    }

    // ── Named Security & Permission Profiles (ADR-0024) ──

    pub fn active_security_profile_name(&self) -> String {
        security_profile::load_active_profile_name(&self.meta)
    }

    pub fn list_security_profiles(&self) -> Vec<SecurityProfile> {
        security_profile::list_all_profiles(&self.meta)
    }

    pub fn get_security_profile(&self, name: &str) -> Option<SecurityProfile> {
        security_profile::resolve_profile(&self.meta, name)
    }

    pub fn apply_security_profile(
        &self,
        name: &str,
    ) -> Result<(SecurityProfile, MeshRbacPolicy), String> {
        security_profile::apply_profile(&self.meta, name)
    }

    pub fn save_custom_security_profile(
        &self,
        name: &str,
        description: Option<&str>,
    ) -> Result<SecurityProfile, String> {
        let current = self
            .get_mesh_policy()
            .map_err(|e| format!("load current mesh policy: {e}"))?;
        security_profile::save_current_as_custom_profile(&self.meta, name, description, &current)
    }

    pub fn delete_custom_security_profile(&self, name: &str) -> Result<bool, String> {
        security_profile::delete_custom_profile(&self.meta, name)
    }

    // ── Write-Only Encrypted Secret Vault (ChaCha20-Poly1305 AEAD) ──

    pub fn vault_set_secret(
        &mut self,
        input: &VaultSecretWriteInput,
    ) -> Result<VaultSecretMeta, StorageError> {
        let mid = self.local_machine_id();
        vault_store::set_secret(&self.vault_secrets, &self.data_dir, &mid, input)
    }

    pub fn vault_list_secrets(&self) -> Result<Vec<VaultSecretMeta>, StorageError> {
        vault_store::list_secrets_meta(&self.vault_secrets)
    }

    pub fn vault_get_secret_meta(&self, name: &str) -> Result<VaultSecretMeta, StorageError> {
        vault_store::get_secret_meta(&self.vault_secrets, name)
    }

    pub fn vault_delete_secret(&mut self, name: &str) -> Result<bool, StorageError> {
        vault_store::delete_secret(&self.vault_secrets, name)
    }

    /// INTERNAL-ONLY secret decryption for outbound Adapter execution inside the daemon.
    /// Never exposed by any JSON-RPC method or CLI subcommand.
    pub fn vault_decrypt_internal_only(
        &self,
        name: &str,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, StorageError> {
        vault_store::decrypt_secret_internal_only(&self.vault_secrets, &self.data_dir, name)
    }

    // ── Multi-Protocol Outbound API Adapters (REST / GraphQL / Protobuf -> Queue) ──

    pub fn upsert_api_adapter(
        &mut self,
        input: &ApiAdapterUpsertInput,
    ) -> Result<ApiAdapterConfig, StorageError> {
        let mid = self.local_machine_id();
        adapter_store::upsert_adapter(&self.api_adapters, &mid, input)
    }

    pub fn get_api_adapter(&self, name: &str) -> Result<ApiAdapterConfig, StorageError> {
        adapter_store::get_adapter(&self.api_adapters, name)
    }

    pub fn list_api_adapters(&self) -> Result<Vec<ApiAdapterConfig>, StorageError> {
        adapter_store::list_adapters(&self.api_adapters)
    }

    pub fn delete_api_adapter(&mut self, name: &str) -> Result<bool, StorageError> {
        adapter_store::delete_adapter(&self.api_adapters, name)
    }

    // ── Native Automation Loops, Run Logs, Adapter Cursors, Webhooks & Flow Specs ──

    pub fn upsert_native_loop(
        &mut self,
        input: &NativeLoopUpsertInput,
    ) -> Result<NativeLoopConfig, StorageError> {
        let mid = self.local_machine_id();
        loop_store::upsert_native_loop(&self.native_loops, &mid, input)
    }

    pub fn save_native_loop(&mut self, cfg: &NativeLoopConfig) -> Result<(), StorageError> {
        loop_store::save_native_loop(&self.native_loops, cfg)
    }

    pub fn get_native_loop(&self, name: &str) -> Result<NativeLoopConfig, StorageError> {
        loop_store::get_native_loop(&self.native_loops, name)
    }

    pub fn list_native_loops(&self) -> Result<Vec<NativeLoopConfig>, StorageError> {
        loop_store::list_native_loops(&self.native_loops)
    }

    pub fn set_native_loop_paused(
        &mut self,
        name: &str,
        paused: bool,
    ) -> Result<NativeLoopConfig, StorageError> {
        loop_store::set_native_loop_paused(&self.native_loops, name, paused)
    }

    pub fn set_native_loop_enabled(
        &mut self,
        name: &str,
        enabled: bool,
    ) -> Result<NativeLoopConfig, StorageError> {
        loop_store::set_native_loop_enabled(&self.native_loops, name, enabled)
    }

    pub fn delete_native_loop(&mut self, name: &str) -> Result<bool, StorageError> {
        loop_store::delete_native_loop(&self.native_loops, name)
    }

    pub fn pause_loops_for_owner_seat(&mut self, seat_id: &str) -> Result<usize, StorageError> {
        loop_store::pause_loops_for_owner_seat(&self.native_loops, seat_id)
    }

    pub fn record_loop_run_log(
        &mut self,
        log: &NativeLoopRunLog,
    ) -> Result<NativeLoopRunLog, StorageError> {
        loop_store::record_loop_run_log(&self.native_loop_runs, log)
    }

    pub fn list_loop_run_logs(
        &self,
        loop_name_opt: Option<&str>,
        limit: usize,
    ) -> Result<Vec<NativeLoopRunLog>, StorageError> {
        loop_store::list_loop_run_logs(&self.native_loop_runs, loop_name_opt, limit)
    }

    pub fn prune_loop_run_logs(&mut self) -> Result<usize, StorageError> {
        loop_store::prune_loop_run_logs(&self.native_loop_runs)
    }

    pub fn get_adapter_cursor(
        &self,
        adapter_name: &str,
        scope_key: &str,
    ) -> Result<Option<AdapterCursorState>, StorageError> {
        loop_store::get_adapter_cursor(&self.adapter_cursors, adapter_name, scope_key)
    }

    pub fn upsert_adapter_cursor(
        &mut self,
        state: &AdapterCursorState,
    ) -> Result<AdapterCursorState, StorageError> {
        let mid = self.local_machine_id();
        loop_store::upsert_adapter_cursor(&self.adapter_cursors, &mid, state)
    }

    pub fn reset_adapter_cursor(
        &mut self,
        adapter_name: &str,
        scope_key: &str,
    ) -> Result<bool, StorageError> {
        loop_store::reset_adapter_cursor(&self.adapter_cursors, adapter_name, scope_key)
    }

    pub fn upsert_webhook(
        &mut self,
        input: &WebhookUpsertInput,
    ) -> Result<WebhookConfig, StorageError> {
        let mid = self.local_machine_id();
        loop_store::upsert_webhook(&self.webhooks, &mid, input)
    }

    pub fn get_webhook(&self, slug: &str) -> Result<WebhookConfig, StorageError> {
        loop_store::get_webhook(&self.webhooks, slug)
    }

    pub fn list_webhooks(&self) -> Result<Vec<WebhookConfig>, StorageError> {
        loop_store::list_webhooks(&self.webhooks)
    }

    pub fn delete_webhook(&mut self, slug: &str) -> Result<bool, StorageError> {
        loop_store::delete_webhook(&self.webhooks, slug)
    }

    pub fn check_and_record_webhook_nonce(
        &mut self,
        slug: &str,
        nonce: &str,
        ttl_secs: u64,
    ) -> Result<bool, StorageError> {
        loop_store::check_and_record_webhook_nonce(&self.webhook_replay_nonces, slug, nonce, ttl_secs)
    }

    pub fn prune_webhook_nonces(&mut self) -> Result<usize, StorageError> {
        loop_store::prune_webhook_nonces(&self.webhook_replay_nonces)
    }

    pub fn upsert_flow_spec(
        &mut self,
        input: &FlowUpsertInput,
    ) -> Result<FlowSpec, StorageError> {
        let mid = self.local_machine_id();
        loop_store::upsert_flow_spec(&self.flow_specs, &mid, input)
    }

    pub fn get_flow_spec(&self, name: &str) -> Result<FlowSpec, StorageError> {
        loop_store::get_flow_spec(&self.flow_specs, name)
    }

    pub fn list_flow_specs(&self) -> Result<Vec<FlowSpec>, StorageError> {
        loop_store::list_flow_specs(&self.flow_specs)
    }

    pub fn delete_flow_spec(&mut self, name: &str) -> Result<bool, StorageError> {
        loop_store::delete_flow_spec(&self.flow_specs, name)
    }

    // ── Durable Inter-Agent Message Queue & Inbox ──

    pub fn pending_agent_msg_counts_handle(
        &self,
    ) -> Arc<std::sync::RwLock<HashMap<String, usize>>> {
        self._guard.pending_agent_msg_counts.clone()
    }

    fn adjust_pending_agent_msg_count(&self, slug: &str, delta: isize) {
        if slug.is_empty() || delta == 0 {
            return;
        }
        if let Ok(mut map) = self._guard.pending_agent_msg_counts.write() {
            if delta > 0 {
                *map.entry(slug.to_string()).or_insert(0) += delta as usize;
            } else {
                let dec = (-delta) as usize;
                if let Some(v) = map.get_mut(slug) {
                    *v = v.saturating_sub(dec);
                    if *v == 0 {
                        map.remove(slug);
                    }
                }
            }
        }
    }

    fn adjust_active_sent_count(&self, from_seat: &str, delta: isize) {
        let slug = queue_store::canonical_seat_slug(from_seat);
        if slug.is_empty() || delta == 0 {
            return;
        }
        if let Ok(mut map) = self._guard.active_sent_agent_msg_counts.write() {
            if delta > 0 {
                *map.entry(slug).or_insert(0) += delta as usize;
            } else {
                let dec = (-delta) as usize;
                if let Some(v) = map.get_mut(&slug) {
                    *v = v.saturating_sub(dec);
                    if *v == 0 {
                        map.remove(&slug);
                    }
                }
            }
        }
    }

    fn resync_agent_msg_counts(&self) {
        if let Ok((pending_map, active_sent_map)) =
            agent_msg_store::scan_active_msg_counts(&self.agent_messages, &self.agent_messages_inbox)
        {
            if let Ok(mut pm) = self._guard.pending_agent_msg_counts.write() {
                *pm = pending_map;
            }
            if let Ok(mut am) = self._guard.active_sent_agent_msg_counts.write() {
                *am = active_sent_map;
            }
        }
    }

    pub fn enqueue_agent_message(
        &mut self,
        input: &AgentMessageEnqueueInput,
        enforce_seat_limit: bool,
    ) -> Result<(QueuedAgentMessage, bool), StorageError> {
        self.enqueue_agent_message_with_origin(input, enforce_seat_limit, false)
    }

    /// Lock-free concurrent enqueue path for standard (non-quota, non-idempotent) control/MCP
    /// messages. Uses Fjall's thread-safe `db.batch().commit()` directly via `&self` so 16+
    /// simultaneous agents sending 240-pair all-to-all bursts execute in true parallel without
    /// serializing behind `Mutex<Storage>`.
    pub fn enqueue_agent_message_concurrent(
        &self,
        input: &AgentMessageEnqueueInput,
        remote_origin: bool,
    ) -> Result<(QueuedAgentMessage, bool), StorageError> {
        let mid = self.local_machine_id();
        let (msg, deduped) = agent_msg_store::enqueue_agent_message_with_origin_and_quota(
            &self.db,
            &self.agent_messages,
            &self.agent_messages_inbox,
            &self.agent_messages_by_corr,
            &mid,
            input,
            false,
            remote_origin,
            None,
        )?;
        if !deduped && msg.status == "pending" {
            self.adjust_pending_agent_msg_count(&msg.to_target_slug, 1);
            self.adjust_active_sent_count(&msg.from_seat, 1);
        }
        Ok((msg, deduped))
    }

    /// Lock-free atomic batch ack for `msg.wait` / `msg.inbox` (1 Fjall WAL commit for N messages).
    pub fn ack_agent_messages_batch_concurrent(
        &self,
        msgs: Vec<QueuedAgentMessage>,
        caller_seat: Option<&str>,
        result: Option<Value>,
    ) -> Result<Vec<QueuedAgentMessage>, StorageError> {
        let (updated, pending_decs, from_decs) = agent_msg_store::ack_agent_messages_batch(
            &self.db,
            &self.agent_messages,
            &self.agent_messages_inbox,
            msgs,
            caller_seat,
            result,
        )?;
        for (slug, cnt) in pending_decs {
            self.adjust_pending_agent_msg_count(&slug, -(cnt as isize));
        }
        for (from, cnt) in from_decs {
            self.adjust_active_sent_count(&from, -(cnt as isize));
        }
        Ok(updated)
    }

    pub fn enqueue_agent_message_with_origin(
        &mut self,
        input: &AgentMessageEnqueueInput,
        enforce_seat_limit: bool,
        remote_origin: bool,
    ) -> Result<(QueuedAgentMessage, bool), StorageError> {
        let mid = self.local_machine_id();
        let cached_from_count = if enforce_seat_limit {
            let from_slug = queue_store::canonical_seat_slug(&input.from_seat);
            let mut c = self
                ._guard
                .active_sent_agent_msg_counts
                .read()
                .ok()
                .and_then(|m| m.get(&from_slug).copied())
                .unwrap_or(0);
            // If cached count hits the cap, resync once to purge any newly expired messages before rejecting!
            if c >= agent_msg_store::MAX_ACTIVE_AGENT_MESSAGES_PER_SEAT {
                self.resync_agent_msg_counts();
                c = self
                    ._guard
                    .active_sent_agent_msg_counts
                    .read()
                    .ok()
                    .and_then(|m| m.get(&from_slug).copied())
                    .unwrap_or(0);
            }
            Some(c)
        } else {
            None
        };
        let (msg, deduped) = agent_msg_store::enqueue_agent_message_with_origin_and_quota(
            &self.db,
            &self.agent_messages,
            &self.agent_messages_inbox,
            &self.agent_messages_by_corr,
            &mid,
            input,
            enforce_seat_limit,
            remote_origin,
            cached_from_count,
        )?;
        if !deduped && msg.status == "pending" {
            self.adjust_pending_agent_msg_count(&msg.to_target_slug, 1);
            self.adjust_active_sent_count(&msg.from_seat, 1);
        }
        Ok((msg, deduped))
    }

    pub fn poll_pending_agent_messages_for_target(
        &self,
        to_machine: Option<&str>,
        to_target: &str,
        is_idle: bool,
        limit: usize,
    ) -> Result<Vec<QueuedAgentMessage>, StorageError> {
        agent_msg_store::poll_pending_messages_for_target(
            &self.agent_messages,
            &self.agent_messages_inbox,
            to_machine,
            to_target,
            is_idle,
            limit,
        )
    }

    pub fn poll_pumpable_pending_agent_messages(
        &self,
        limit: usize,
    ) -> Result<Vec<QueuedAgentMessage>, StorageError> {
        agent_msg_store::poll_pumpable_pending_messages(
            &self.agent_messages,
            &self.agent_messages_inbox,
            limit,
        )
    }

    pub fn list_agent_inbox_messages(
        &self,
        recipient: &str,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<QueuedAgentMessage>, StorageError> {
        let (rows, expired_count) = agent_msg_store::list_inbox_messages_with_expiry(
            &self.db,
            &self.agent_messages,
            &self.agent_messages_inbox,
            recipient,
            status,
            limit,
        )?;
        if expired_count > 0 {
            self.resync_agent_msg_counts();
        }
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn list_agent_messages(
        &self,
        recipient: Option<&str>,
        from_seat: Option<&str>,
        thread_id: Option<&str>,
        status: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<QueuedAgentMessage>, usize), StorageError> {
        agent_msg_store::list_agent_messages(
            &self.agent_messages,
            &self.agent_messages_inbox,
            &self.agent_messages_by_corr,
            recipient,
            from_seat,
            thread_id,
            status,
            offset,
            limit,
        )
    }

    pub fn get_agent_message(&self, msg_id: &str) -> Result<QueuedAgentMessage, StorageError> {
        agent_msg_store::get_agent_message(&self.agent_messages, msg_id)
    }

    pub fn mark_agent_message_wake_nudged(&mut self, msg_id: &str) -> Result<(), StorageError> {
        agent_msg_store::mark_message_wake_nudged(
            &self.db,
            &self.agent_messages,
            &self.agent_messages_inbox,
            msg_id,
        )
    }

    pub fn mark_agent_message_delivered(
        &mut self,
        msg_id: &str,
        lease_ms: Option<u64>,
    ) -> Result<QueuedAgentMessage, StorageError> {
        let res = agent_msg_store::mark_message_delivered(
            &self.db,
            &self.agent_messages,
            &self.agent_messages_inbox,
            msg_id,
            lease_ms,
        );
        match &res {
            Ok(msg) => self.adjust_pending_agent_msg_count(&msg.to_target_slug, -1),
            Err(_) => {
                // If it expired during delivery claim, resync counts accurately.
                if let Ok(fresh) = agent_msg_store::scan_pending_counts_by_slug(
                    &self.agent_messages,
                    &self.agent_messages_inbox,
                ) && let Ok(mut map) = self._guard.pending_agent_msg_counts.write()
                {
                    *map = fresh;
                }
            }
        }
        res
    }

    pub fn ack_agent_message(
        &mut self,
        msg_id: &str,
        caller_seat_opt: Option<&str>,
        result: Option<Value>,
    ) -> Result<QueuedAgentMessage, StorageError> {
        let (msg, was_pending) = agent_msg_store::ack_agent_message(
            &self.db,
            &self.agent_messages,
            &self.agent_messages_inbox,
            msg_id,
            caller_seat_opt,
            result,
        )?;
        if was_pending {
            self.adjust_pending_agent_msg_count(&msg.to_target_slug, -1);
        }
        self.adjust_active_sent_count(&msg.from_seat, -1);
        Ok(msg)
    }

    pub fn fail_or_retry_agent_message(
        &mut self,
        msg_id: &str,
        err: &str,
        force_fail: bool,
    ) -> Result<QueuedAgentMessage, StorageError> {
        let (msg, prev_status) = agent_msg_store::fail_or_retry_agent_message(
            &self.db,
            &self.agent_messages,
            &self.agent_messages_inbox,
            msg_id,
            err,
            force_fail,
        )?;
        if prev_status == "pending" && msg.status != "pending" {
            self.adjust_pending_agent_msg_count(&msg.to_target_slug, -1);
        } else if prev_status != "pending" && msg.status == "pending" {
            self.adjust_pending_agent_msg_count(&msg.to_target_slug, 1);
        }
        if matches!(msg.status.as_str(), "failed" | "expired") {
            self.adjust_active_sent_count(&msg.from_seat, -1);
        }
        Ok(msg)
    }

    pub fn maintain_agent_messages(
        &mut self,
    ) -> Result<AgentMessageMaintenanceReport, StorageError> {
        let report = agent_msg_store::maintain_agent_messages(
            &self.db,
            &self.agent_messages,
            &self.agent_messages_inbox,
            &self.agent_messages_by_corr,
        )?;
        if report.expired > 0 || report.reclaimed_leases > 0 || report.pruned_terminal > 0 {
            self.resync_agent_msg_counts();
        }
        Ok(report)
    }

    /// Runs periodic maintenance across all automation keyspaces (work queues, loop run logs,
    /// webhook replay nonces, and inter-agent messages).
    pub fn maintain_automation_stores(
        &mut self,
    ) -> Result<AutomationMaintenanceReport, StorageError> {
        let queues = self.maintain_work_queues()?;
        let pruned_loop_runs = self.prune_loop_run_logs()?;
        let pruned_webhook_nonces = self.prune_webhook_nonces()?;
        let agent_messages = self.maintain_agent_messages()?;
        Ok(AutomationMaintenanceReport {
            queues,
            pruned_loop_runs,
            pruned_webhook_nonces,
            agent_messages,
        })
    }
}

/// Matches `seat_id` across interactive pane aliases (`pane-x3m`, `m:w:t:px3m`, `w:t:px3m`, `px3m`)
/// while strictly isolating run-scoped seats (`run_alpha:coder` != `run_beta:coder`) and NEVER
/// treating empty string `""` or wildcard `"all"` as a match for authorization safety.
pub fn seat_id_matches(stored: Option<&str>, filter: &str) -> bool {
    let Some(st_raw) = stored else {
        return false;
    };
    let st = st_raw.trim();
    let f = filter.trim();
    if st.is_empty()
        || f.is_empty()
        || f.eq_ignore_ascii_case("all")
        || st.eq_ignore_ascii_case("all")
    {
        return false;
    }
    if st.eq_ignore_ascii_case(f) {
        return true;
    }
    let canonical_key = |raw: &str| -> String {
        let low = raw.trim().to_ascii_lowercase();
        if low.contains(':') {
            let segs: Vec<&str> = low.split(':').collect();
            if queue_store::is_interactive_pane_address(&segs) {
                return queue_store::strip_pane_alias(segs[segs.len() - 1], true).to_string();
            }
            return low;
        }
        queue_store::strip_pane_alias(&low, false).to_string()
    };
    let k1 = canonical_key(st);
    let k2 = canonical_key(f);
    !k1.is_empty() && k1 == k2
}

fn trace_harness_name(t: &StoredTrace) -> String {
    if let Some(h) = t
        .attributes
        .get("harness")
        .or_else(|| t.attributes.get("gen_ai.system"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return h.to_string();
    }
    if let Some(ref a) = t.agent {
        let base = a.split(':').next().unwrap_or(a).trim();
        if !base.is_empty() {
            return base.to_string();
        }
    }
    "lattice".to_string()
}

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

/// Derives a crisp 1-2 word task description from a Bundle Run's inputs for sidebar display.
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
    let raw = [
        "question",
        "requirements",
        "task",
        "prompt",
        "backend_spec",
        "audit_question",
    ]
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
    use fjall::Readable;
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
                .start_bundle_run(
                    "lattice.coding-pcr",
                    Some("1.0.0"),
                    &json!({"repo": "/r"}),
                    None,
                    None,
                )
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
            assert!(
                tmp.path()
                    .join("runs")
                    .join(&run_id)
                    .join("artifacts/plan.md")
                    .exists()
            );
        }

        // Simulate daemon restart against the same data_dir
        let store2 = Storage::open(tmp.path()).unwrap();
        assert!(store2.recover_unacked_outbox_count().unwrap() >= 1);
        let hits = store2
            .search_transcripts("checkpoint", Some(&run_id))
            .unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn semantic_memory_hybrid_recall_dedup_pin_and_cron_schedules() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Storage::open(tmp.path()).unwrap();

        assert!(!store.cron_scheduler_enabled());
        assert!(!store.semantic_memory_enabled());
        assert!(!store.hotwash_enabled());
        assert!(!store.hotwash_active());

        let m1 = store
            .upsert_memory(MemoryInput {
                scope: "repo".into(),
                scope_key: "/repos/demo".into(),
                category: "semantic".into(),
                title: "Use pnpm workspace".into(),
                content: "Always run pnpm test instead of npm in the demo repo.".into(),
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

        let m1_dup = store
            .upsert_memory(MemoryInput {
                scope: "repo".into(),
                scope_key: "/repos/demo".into(),
                category: "convention".into(),
                title: "use pnpm workspace".into(),
                content: "Always run pnpm test --filter in demo.".into(),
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

        let recalled = store
            .recall_for_step(
                Some("/repos/demo"),
                None,
                "how to run pnpm tests",
                Some(&[0.95, 0.05, 0.0]),
                5,
            )
            .unwrap();
        assert!(!recalled.is_empty());
        assert_eq!(recalled[0].memory_id, m1.memory_id);

        let unpinned = store.set_memory_pinned(&m2.memory_id, false).unwrap();
        assert!(!unpinned.pinned);
        assert!(store.delete_memory(&m2.memory_id).unwrap());

        let parsed = ParsedCron::parse("0 */6 * * *").unwrap();
        let next = parsed.next_after(UtcDateTime::now()).unwrap();
        assert_eq!(next.minute(), 0);
        assert!(ParsedCron::parse("bad cron").is_err());

        let sch = store
            .upsert_schedule(CronScheduleInput {
                schedule_id: None,
                name: "Nightly Hotwash".into(),
                bundle_id: "lattice.hotwash".into(),
                bundle_version: Some("1.1.0".into()),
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

    #[test]
    fn fjall_hot_cold_memory_partitions_and_concurrent_multiwriter() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(dir.path()).unwrap();

        let m_hot = store
            .upsert_memory(MemoryInput {
                scope: "global".into(),
                category: "semantic".into(),
                title: "Active Redis cache rule".into(),
                content: "Redis lives on port 6379 for sessions.".into(),
                importance: Some(4),
                ..Default::default()
            })
            .unwrap();
        let m_stale = store
            .upsert_memory(MemoryInput {
                scope: "global".into(),
                category: "episodic".into(),
                title: "Legacy Kafka topic".into(),
                content: "Old Kafka migration note from last quarter.".into(),
                importance: Some(2),
                ..Default::default()
            })
            .unwrap();
        let m_ancient = store
            .upsert_memory(MemoryInput {
                scope: "global".into(),
                category: "episodic".into(),
                title: "Ancient unused note".into(),
                content: "Unrecalled ancient log line.".into(),
                importance: Some(1),
                ..Default::default()
            })
            .unwrap();
        let m_pinned = store
            .upsert_memory(MemoryInput {
                scope: "global".into(),
                category: "procedural".into(),
                title: "Pinned deployment guard".into(),
                content: "Never force push main.".into(),
                pinned: true,
                importance: Some(5),
                ..Default::default()
            })
            .unwrap();

        // Backdate timestamps directly in Fjall keyspaces to simulate 35d & 120d inactivity
        let d35 = UtcDateTime::now().checked_add_days(-35).unwrap().to_rfc3339();
        let d120 = UtcDateTime::now().checked_add_days(-120).unwrap().to_rfc3339();

        // 1. m_stale -> 35 days unused in hot (should demote to cold)
        {
            let mut sm: memory::StoredMemory =
                serde_json::from_slice(&store.memories_hot.get(&m_stale.memory_id).unwrap().unwrap())
                    .unwrap();
            sm.record.last_accessed_at = d35.clone();
            sm.record.updated_at = d35;
            store
                .memories_hot
                .insert(&m_stale.memory_id, serde_json::to_vec(&sm).unwrap())
                .unwrap();
        }
        // 2. m_ancient -> 120 days in physical cold keyspace (should roll off permanently)
        {
            let mut sm: memory::StoredMemory = serde_json::from_slice(
                &store.memories_hot.get(&m_ancient.memory_id).unwrap().unwrap(),
            )
            .unwrap();
            sm.record.tier = "cold".to_string();
            sm.record.last_accessed_at = d120.clone();
            sm.record.updated_at = d120.clone();
            sm.record.cold_since = Some(d120.clone());
            let mut batch = store.db.batch();
            batch.remove(&store.memories_hot, &m_ancient.memory_id);
            batch.insert(
                &store.memories_cold,
                &m_ancient.memory_id,
                serde_json::to_vec(&sm).unwrap(),
            );
            batch.commit().unwrap();
        }
        // 3. m_pinned -> 120 days old in hot, pinned (must stay hot & never demote or roll off)
        {
            let mut sm: memory::StoredMemory = serde_json::from_slice(
                &store.memories_hot.get(&m_pinned.memory_id).unwrap().unwrap(),
            )
            .unwrap();
            sm.record.last_accessed_at = d120.clone();
            sm.record.updated_at = d120;
            store
                .memories_hot
                .insert(&m_pinned.memory_id, serde_json::to_vec(&sm).unwrap())
                .unwrap();
        }

        let rep = store.maintain_memory_tiers(Some(30), Some(60), 100).unwrap();
        assert_eq!(rep.demoted_to_cold, 1);
        assert_eq!(rep.rolled_off_cold, 1);
        assert_eq!(rep.hot_count, 2);
        assert_eq!(rep.cold_count, 1);
        assert!(store.memories_cold.contains_key(&m_stale.memory_id).unwrap());
        assert!(!store.memories_hot.contains_key(&m_stale.memory_id).unwrap());
        assert!(!store.memories_cold.contains_key(&m_ancient.memory_id).unwrap());

        // Hot hit returns without touching cold keyspace
        let hit_hot = store
            .search_memories_tiered("Redis cache", None, None, None, None, true, None, 5)
            .unwrap();
        assert_eq!(hit_hot.tier_used, "hot");
        assert!(!hit_hot.checked_cold);
        assert_eq!(hit_hot.memories[0].memory_id, m_hot.memory_id);

        // Hot miss + skip_cold skips cold cleanly
        let skip = store
            .search_memories_tiered("Legacy Kafka", None, None, None, None, false, None, 5)
            .unwrap();
        assert_eq!(skip.tier_used, "none");
        assert!(!skip.checked_cold);
        assert!(skip.skipped_cold);

        // Hot miss + cold miss -> checked_cold=true, skipped_cold=true
        let miss_all = store
            .search_memories_tiered(
                "totally_nonexistent_token_xyz",
                None,
                None,
                None,
                None,
                true,
                None,
                5,
            )
            .unwrap();
        assert_eq!(miss_all.tier_used, "none");
        assert!(miss_all.checked_cold);
        assert!(miss_all.skipped_cold);

        // Hot miss + cold hit -> returns cold memory AND promotes it atomically back to hot
        let hit_cold = store
            .search_memories_tiered("Legacy Kafka", None, None, None, None, true, None, 5)
            .unwrap();
        assert_eq!(hit_cold.tier_used, "cold");
        assert!(hit_cold.checked_cold);
        assert_eq!(hit_cold.promoted_from_cold, 1);
        assert_eq!(hit_cold.memories[0].tier, "hot");
        assert!(store.memories_hot.contains_key(&m_stale.memory_id).unwrap());
        assert!(!store.memories_cold.contains_key(&m_stale.memory_id).unwrap());

        // Native Fjall concurrent multi-writer + MVCC snapshots across 4 threads simultaneously
        let handles: Vec<_> = (0..4)
            .map(|tid| {
                let mut h = store.concurrent_handle();
                std::thread::spawn(move || {
                    for i in 0..10 {
                        let rec = h
                            .upsert_memory(MemoryInput {
                                scope: "global".into(),
                                category: "episodic".into(),
                                title: format!("fjall-mw-{tid}-{i}"),
                                content: "Pure-Rust Fjall concurrent multi-writer test".into(),
                                importance: Some(2),
                                ..Default::default()
                            })
                            .unwrap();
                        assert_eq!(rec.tier, "hot");
                        let snap = h.snapshot();
                        assert!(snap.get(&h.memories_hot, &rec.memory_id).unwrap().is_some());
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let (hot_final, cold_final) = store.memory_tier_counts().unwrap();
        assert_eq!(hot_final, 3 + 40);
        assert_eq!(cold_final, 0);

        let ckpt = store.compact_and_checkpoint().unwrap();
        assert_eq!(ckpt["engine"].as_str(), Some(STORAGE_ENGINE_ID));
    }

    #[test]
    fn fjall_embedded_work_queue_priority_idempotency_leases_backoff_dlq_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(dir.path()).unwrap();

        let q = store
            .create_work_queue(&WorkQueueCreateInput {
                name: "tickets".into(),
                description: "Support ticket ingestion".into(),
                default_max_attempts: Some(2),
                backoff_base_ms: Some(100),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(q.name, "tickets");

        // Push low + high priority + idempotent duplicate + delayed job
        let (j_low, dup1) = store
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "tickets".into(),
                job_type: Some("triage".into()),
                payload: json!({ "ticket": 101 }),
                priority: Some(1),
                idempotency_key: Some("tk-101".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!dup1);

        let (j_dup, dup2) = store
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "tickets".into(),
                job_type: Some("triage".into()),
                payload: json!({ "ticket": 101 }),
                idempotency_key: Some("tk-101".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(dup2);
        assert_eq!(j_dup.job_id, j_low.job_id);

        let (j_hi, _) = store
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "tickets".into(),
                job_type: Some("urgent".into()),
                payload: json!({ "ticket": 999 }),
                priority: Some(50),
                ..Default::default()
            })
            .unwrap();

        let (_j_delayed, _) = store
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "tickets".into(),
                job_type: Some("followup".into()),
                payload: json!({ "ticket": 202 }),
                delay_ms: Some(60_000),
                ..Default::default()
            })
            .unwrap();

        // Highest priority dequeued first; delayed job skipped
        let pulled = store
            .pull_work_queue_jobs("tickets", 1, "agent-1", Some("laptop"), Some(30_000))
            .unwrap();
        assert_eq!(pulled.len(), 1);
        assert_eq!(pulled[0].job_id, j_hi.job_id);
        assert_eq!(pulled[0].attempts, 1);
        assert_eq!(pulled[0].leased_by_machine_id.as_deref(), Some("laptop"));

        // Heartbeat & Ack with structured result
        let hb = store
            .heartbeat_work_queue_job(Some("tickets"), &j_hi.job_id, Some("agent-1"), Some(45_000))
            .unwrap();
        assert_eq!(hb.status, "leased");
        let acked = store
            .ack_work_queue_job(
                Some("tickets"),
                &j_hi.job_id,
                Some("agent-1"),
                Some(json!({ "resolved": true })),
            )
            .unwrap();
        assert_eq!(acked.status, "completed");

        // Pull low priority, nack twice -> moves to DLQ ("dead")
        let p2 = store
            .pull_work_queue_jobs("tickets", 1, "agent-2", None, None)
            .unwrap();
        assert_eq!(p2[0].job_id, j_low.job_id);
        let n1 = store
            .nack_work_queue_job(Some("tickets"), &j_low.job_id, Some("agent-2"), Some("timeout"), Some(0), false)
            .unwrap();
        assert_eq!(n1.status, "pending");
        let p3 = store
            .pull_work_queue_jobs("tickets", 1, "agent-2", None, None)
            .unwrap();
        assert_eq!(p3[0].attempts, 2);
        let n2 = store
            .nack_work_queue_job(Some("tickets"), &j_low.job_id, Some("agent-2"), Some("still failing"), None, false)
            .unwrap();
        assert_eq!(n2.status, "dead");

        let stats = store.work_queue_stats("tickets").unwrap();
        assert_eq!(stats.completed, 1);
        assert_eq!(stats.dead, 1);
        assert_eq!(stats.delayed, 1);

        // Replay DLQ -> returns to ready pending with attempts=0
        let replayed = store.replay_work_queue_dlq("tickets", None).unwrap();
        assert_eq!(replayed, 1);
        let j_replayed = store.get_work_queue_job(Some("tickets"), &j_low.job_id).unwrap();
        assert_eq!(j_replayed.status, "pending");
        assert_eq!(j_replayed.attempts, 0);

        // Pause prevents pulls
        store.set_work_queue_paused("tickets", true).unwrap();
        assert!(store.pull_work_queue_jobs("tickets", 5, "agent-1", None, None).unwrap().is_empty());
    }

    #[test]
    fn write_only_aead_vault_encrypts_at_rest_validates_pem_and_never_exposes_plaintext_in_meta() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(dir.path()).unwrap();

        let meta1 = store
            .vault_set_secret(&VaultSecretWriteInput {
                name: "stripe_live_token".into(),
                kind: Some("token".into()),
                description: "Billing API bearer token".into(),
                secret_bytes: zeroize::Zeroizing::new(b"sk_live_super_secret_987654".to_vec()),
            })
            .unwrap();
        assert_eq!(meta1.version, 1);
        assert_eq!(meta1.kind, "token");
        // Serialized metadata MUST NOT contain plaintext!
        let meta_json = serde_json::to_string(&meta1).unwrap();
        assert!(!meta_json.contains("sk_live_super_secret"));

        // Raw Fjall value MUST NOT contain plaintext!
        let raw_bytes = store.vault_secrets.get("stripe_live_token").unwrap().unwrap();
        assert!(!String::from_utf8_lossy(&raw_bytes).contains("sk_live_super_secret"));

        // Internal-only decryption succeeds and matches exact bytes
        let dec = store.vault_decrypt_internal_only("stripe_live_token").unwrap();
        assert_eq!(dec.as_slice(), b"sk_live_super_secret_987654");

        // Rotating bumps version and changes fingerprint
        let meta2 = store
            .vault_set_secret(&VaultSecretWriteInput {
                name: "stripe_live_token".into(),
                kind: Some("token".into()),
                description: String::new(),
                secret_bytes: zeroize::Zeroizing::new(b"sk_live_rotated_new_secret".to_vec()),
            })
            .unwrap();
        assert_eq!(meta2.version, 2);
        assert_ne!(meta1.fingerprint, meta2.fingerprint);

        // PEM kind rejects non-PEM garbage
        assert!(
            store
                .vault_set_secret(&VaultSecretWriteInput {
                    name: "corp_ca".into(),
                    kind: Some("ca_cert".into()),
                    description: String::new(),
                    secret_bytes: zeroize::Zeroizing::new(b"not a pem".to_vec()),
                })
                .is_err()
        );
    }

    #[test]
    fn security_vault_key_perms_symlink_rejection_size_caps_and_adapter_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(dir.path()).unwrap();

        // 1. Trigger vault.key creation and verify strict 0600 permissions on Unix
        store
            .vault_set_secret(&VaultSecretWriteInput {
                name: "k1".into(),
                kind: Some("token".into()),
                description: String::new(),
                secret_bytes: zeroize::Zeroizing::new(b"secret_value_ok".to_vec()),
            })
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(dir.path().join("state/vault.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "vault.key must be 0600");
        }

        // 2. Reject oversized Vault secret (> 1 MiB)
        assert!(
            store
                .vault_set_secret(&VaultSecretWriteInput {
                    name: "huge_secret".into(),
                    kind: Some("secret".into()),
                    description: String::new(),
                    secret_bytes: zeroize::Zeroizing::new(vec![b'A'; 1024 * 1024 + 1]),
                })
                .is_err()
        );

        // 3. Reject oversized Work Queue payload (> 2 MiB)
        let big_str = "x".repeat(2 * 1024 * 1024 + 64);
        assert!(
            store
                .push_work_queue_job(&WorkQueuePushInput {
                    queue: "sec-q".into(),
                    payload: json!({ "blob": big_str }),
                    ..Default::default()
                })
                .is_err()
        );

        // 4. Reject adapter with template in URL authority, @ userinfo, or CRLF headers
        assert!(
            store
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "bad-host-tpl".into(),
                    url: "https://{{evil_host}}/api".into(),
                    ..Default::default()
                })
                .is_err()
        );
        assert!(
            store
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "bad-userinfo".into(),
                    url: "https://good.com@evil.com/api".into(),
                    ..Default::default()
                })
                .is_err()
        );
        let mut bad_hdrs = std::collections::BTreeMap::new();
        bad_hdrs.insert("X-Test".into(), "ok\r\nX-Injected: evil".into());
        assert!(
            store
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "bad-crlf-hdr".into(),
                    url: "https://api.example.com/v1".into(),
                    headers: bad_hdrs,
                    ..Default::default()
                })
                .is_err()
        );

        // 5. Reject symlinked vault.key file
        #[cfg(unix)]
        {
            let dir2 = tempfile::tempdir().unwrap();
            let state2 = dir2.path().join("state");
            std::fs::create_dir_all(&state2).unwrap();
            let decoy = dir2.path().join("decoy.key");
            std::fs::write(&decoy, [0x42u8; 32]).unwrap();
            std::os::unix::fs::symlink(&decoy, state2.join("vault.key")).unwrap();
            let mut store2 = Storage::open(dir2.path()).unwrap();
            let err = store2
                .vault_set_secret(&VaultSecretWriteInput {
                    name: "sym_test".into(),
                    kind: Some("token".into()),
                    description: String::new(),
                    secret_bytes: zeroize::Zeroizing::new(b"value".to_vec()),
                })
                .unwrap_err();
            assert!(
                err.to_string().contains("symlink"),
                "expected symlink error, got: {err}"
            );
        }

        // 6. Work queue ack/nack require leased status + matching worker_id; cron rejects huge step overflow
        let (job, _) = store
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "sec-q".into(),
                payload: json!({"task": "x"}),
                ..Default::default()
            })
            .unwrap();
        // Cannot ack or force-dead an unleased pending job
        assert!(
            store
                .ack_work_queue_job(Some("sec-q"), &job.job_id, Some("attacker"), None)
                .is_err()
        );
        assert!(
            store
                .nack_work_queue_job(Some("sec-q"), &job.job_id, Some("attacker"), Some("x"), None, true)
                .is_err()
        );
        let leased = store
            .pull_work_queue_jobs("sec-q", 1, "worker-a", None, Some(30_000))
            .unwrap();
        assert_eq!(leased.len(), 1);
        // Impersonating worker cannot ack or nack worker-a's leased job
        assert!(
            store
                .ack_work_queue_job(Some("sec-q"), &job.job_id, Some("worker-b"), None)
                .is_err()
        );
        assert!(
            store
                .ack_work_queue_job(Some("sec-q"), &job.job_id, Some("worker-a"), None)
                .is_ok()
        );
        // Cron step overflow is rejected cleanly without panic
        assert!(ParsedCron::parse("1-5/18446744073709551615 * * * *").is_err());
        // Adapter auth.header_name rejects HTTP framing headers
        assert!(
            store
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "bad-framing-auth".into(),
                    url: "https://api.example.com/v1".into(),
                    auth: Some(ApiAdapterAuth {
                        kind: "header".into(),
                        secret_name: Some("tok".into()),
                        header_name: Some("Transfer-Encoding".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .is_err()
        );
    }

    #[test]
    fn transform_ast_validation_enforces_depth_counts_paths_regex_and_targets() {
        // Valid nested filter
        let good_filter = FilterExpr::All {
            rules: vec![
                FilterExpr::Rule(FilterRule {
                    path: "event.type".into(),
                    op: FilterOp::Eq,
                    value: json!("issue.opened"),
                    case_insensitive: true,
                }),
                FilterExpr::Not {
                    rule: Box::new(FilterExpr::Rule(FilterRule {
                        path: "labels".into(),
                        op: FilterOp::In,
                        value: json!(["wontfix", "duplicate"]),
                        case_insensitive: false,
                    })),
                },
            ],
        };
        assert!(validate_filter_expr(&good_filter).is_ok());

        // Exceeds MAX_FILTER_DEPTH (8)
        let mut deep = FilterExpr::Rule(FilterRule {
            path: "a".into(),
            op: FilterOp::Exists,
            value: Value::Null,
            case_insensitive: false,
        });
        for _ in 0..MAX_FILTER_DEPTH {
            deep = FilterExpr::Not {
                rule: Box::new(deep),
            };
        }
        assert!(validate_filter_expr(&deep).is_err());

        // Exceeds MAX_FILTER_PREDICATES (32)
        let many_rules: Vec<FilterExpr> = (0..=MAX_FILTER_PREDICATES)
            .map(|i| {
                FilterExpr::Rule(FilterRule {
                    path: format!("f{i}"),
                    op: FilterOp::Exists,
                    value: Value::Null,
                    case_insensitive: false,
                })
            })
            .collect();
        assert!(validate_filter_expr(&FilterExpr::Any { rules: many_rules }).is_err());

        // Bad dot-paths (`..`, leading `.`, control char)
        assert!(validate_dot_path("a..b").is_err());
        assert!(validate_dot_path(".leading").is_err());
        assert!(validate_dot_path("bad\npath").is_err());
        assert!(validate_dot_path("").is_err());

        // Regex pattern > 1024 bytes rejected
        let long_regex = FilterExpr::Rule(FilterRule {
            path: "msg".into(),
            op: FilterOp::Regex,
            value: json!("a".repeat(MAX_REGEX_PATTERN_BYTES + 1)),
            case_insensitive: false,
        });
        assert!(validate_filter_expr(&long_regex).is_err());

        // TransformSpec exceeding MAX_TRANSFORM_OPS (64) rejected
        let big_transform = TransformSpec {
            pick: (0..=MAX_TRANSFORM_OPS).map(|i| format!("field_{i}")).collect(),
            ..Default::default()
        };
        assert!(validate_transform_spec(&big_transform).is_err());

        // Valid routes with machine:queue slug prefix
        let routes = vec![RouteRule {
            name: "gpu-route".into(),
            when: Some(good_filter),
            transform: Some(TransformSpec {
                pick: vec!["event.id".into(), "event.type".into()],
                ..Default::default()
            }),
            target_queue: Some("gpu-box:agent:x3m:jobs".into()),
            priority: Some(10),
            ..Default::default()
        }];
        assert!(validate_route_rules(&routes).is_ok());
        assert!(validate_target_queue_ref("laptop:tickets").is_ok());
        assert!(validate_target_queue_ref("bad::queue").is_err());

        // Exceeds MAX_ROUTE_RULES (32) rejected
        let too_many_routes: Vec<RouteRule> = (0..=MAX_ROUTE_RULES)
            .map(|i| RouteRule {
                name: format!("r{i}"),
                drop: true,
                ..Default::default()
            })
            .collect();
        assert!(validate_route_rules(&too_many_routes).is_err());
    }

    #[test]
    fn vault_new_secret_kinds_and_adapter_extended_config_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(dir.path()).unwrap();

        assert_eq!(normalize_secret_kind("hmac"), "webhook_secret");
        assert_eq!(normalize_secret_kind("signing_secret"), "webhook_secret");
        assert_eq!(normalize_secret_kind("server_cert"), "server_cert");
        assert_eq!(normalize_secret_kind("server_key"), "server_key");
        assert_eq!(normalize_secret_kind("ca_key"), "ca_key");

        let wh_meta = store
            .vault_set_secret(&VaultSecretWriteInput {
                name: "gh_hook".into(),
                kind: Some("hmac".into()),
                description: "GitHub webhook HMAC".into(),
                secret_bytes: zeroize::Zeroizing::new(b"whsec_abc123".to_vec()),
            })
            .unwrap();
        assert_eq!(wh_meta.kind, "webhook_secret");

        // PEM kinds server_cert / server_key / ca_key reject non-PEM and accept PEM
        for kind in ["server_cert", "server_key", "ca_key"] {
            assert!(
                store
                    .vault_set_secret(&VaultSecretWriteInput {
                        name: format!("bad_{kind}"),
                        kind: Some(kind.into()),
                        description: String::new(),
                        secret_bytes: zeroize::Zeroizing::new(b"raw bytes".to_vec()),
                    })
                    .is_err()
            );
            let ok = store
                .vault_set_secret(&VaultSecretWriteInput {
                    name: format!("good_{kind}"),
                    kind: Some(kind.into()),
                    description: String::new(),
                    secret_bytes: zeroize::Zeroizing::new(
                        b"-----BEGIN TEST-----\nAAAA\n-----END TEST-----\n".to_vec(),
                    ),
                })
                .unwrap();
            assert_eq!(ok.kind, kind);
        }

        // Adapter pagination, retry, redirect, proto_fields, allow_adapter_invoke default true
        let mut proto_fields = std::collections::BTreeMap::new();
        proto_fields.insert(1, "ticket_id".into());
        proto_fields.insert(2, "title".into());
        let adp = store
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "jira-poller".into(),
                url: "https://api.example.com/v1/issues".into(),
                pagination: Some(AdapterPaginationConfig {
                    mode: "cursor".into(),
                    next_cursor_path: Some("meta.next_cursor".into()),
                    max_pages: 99, // clamped to 50
                    cursor_param: Some("cursor".into()),
                    cursor_location: "query".into(),
                    stop_on_empty: true,
                    ..Default::default()
                }),
                retry: Some(AdapterRetryConfig {
                    max_retries: 25, // clamped to 10
                    retry_base_ms: 250,
                    retry_max_ms: 5_000,
                    retry_statuses: vec![429, 503],
                    respect_retry_after: true,
                }),
                redirect: Some(AdapterRedirectPolicy {
                    follow_redirects: true,
                    max_redirects: 9, // clamped to 5
                    same_origin_only: true,
                }),
                proto_fields,
                target_machine: Some("build-box".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(adp.pagination.max_pages, 50);
        assert_eq!(adp.retry.max_retries, 10);
        assert_eq!(adp.redirect.max_redirects, 5);
        assert!(adp.allow_adapter_invoke);
        assert_eq!(adp.target_machine.as_deref(), Some("build-box"));

        // Reserved protobuf tag 19000 rejected
        let mut bad_proto = std::collections::BTreeMap::new();
        bad_proto.insert(19_000, "reserved_field".into());
        assert!(
            store
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "bad-proto".into(),
                    url: "https://api.example.com/rpc".into(),
                    proto_fields: bad_proto,
                    ..Default::default()
                })
                .is_err()
        );
    }

    #[test]
    fn queue_store_backpressure_ttl_expiry_one_hop_dlq_maintenance_and_seat_scope() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(dir.path()).unwrap();

        // Self-DLQ rejected
        assert!(
            store
                .create_work_queue(&WorkQueueCreateInput {
                    name: "self-loop".into(),
                    dead_letter_queue: Some("self-loop".into()),
                    ..Default::default()
                })
                .is_err()
        );

        // Configure primary -> dlq1 -> dlq2 (1-hop guard must stop at dlq1!)
        store
            .create_work_queue(&WorkQueueCreateInput {
                name: "dlq2".into(),
                default_max_attempts: Some(1),
                ..Default::default()
            })
            .unwrap();
        store
            .create_work_queue(&WorkQueueCreateInput {
                name: "dlq1".into(),
                default_max_attempts: Some(1),
                dead_letter_queue: Some("dlq2".into()),
                ..Default::default()
            })
            .unwrap();
        store
            .create_work_queue(&WorkQueueCreateInput {
                name: "primary".into(),
                max_depth: Some(2),
                default_max_attempts: Some(1),
                dead_letter_queue: Some("dlq1".into()),
                completed_retention_ms: Some(60_000),
                ..Default::default()
            })
            .unwrap();

        // Push 2 jobs -> ok; 3rd hits CapacityExceeded
        let (j1, _) = store
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "primary".into(),
                payload: json!({ "n": 1 }),
                idempotency_key: Some("k1".into()),
                ..Default::default()
            })
            .unwrap();
        let (_j2, _) = store
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "primary".into(),
                payload: json!({ "n": 2 }),
                ttl_ms: Some(120), // stays live for backpressure check, expires right after sleep
                ..Default::default()
            })
            .unwrap();
        assert!(matches!(
            store.push_work_queue_job(&WorkQueuePushInput {
                queue: "primary".into(),
                payload: json!({ "n": 3 }),
                ..Default::default()
            }),
            Err(StorageError::CapacityExceeded(_))
        ));

        // Legacy plain-string idempotency entry still deduplicates cleanly
        store
            .work_queue_idempotency
            .insert("primary\0legacy-key", j1.job_id.as_bytes())
            .unwrap();
        let (dedup_job, was_dup) = store
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "primary".into(),
                payload: json!({ "n": 99 }),
                idempotency_key: Some("legacy-key".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(was_dup);
        assert_eq!(dedup_job.job_id, j1.job_id);

        // Wait briefly so j2 TTL expires, then pull -> only j1 is pulled, j2 marked expired
        std::thread::sleep(std::time::Duration::from_millis(160));
        let pulled = store
            .pull_work_queue_jobs("primary", 10, "w1", None, Some(30_000))
            .unwrap();
        assert_eq!(pulled.len(), 1);
        assert_eq!(pulled[0].job_id, j1.job_id);

        let stats_after_pull = store.work_queue_stats("primary").unwrap();
        assert_eq!(stats_after_pull.expired, 1);
        assert_eq!(stats_after_pull.max_depth, Some(2));

        // Nack j1 at max_attempts=1 -> status="dead" AND atomically routed to dlq1 (1-hop)
        let dead_j1 = store
            .nack_work_queue_job(Some("primary"), &j1.job_id, Some("w1"), Some("boom"), None, false)
            .unwrap();
        assert_eq!(dead_j1.status, "dead");

        let (dlq1_jobs, _) = store.list_work_queue_jobs("dlq1", None, 0, 10).unwrap();
        assert_eq!(dlq1_jobs.len(), 1);
        assert_eq!(dlq1_jobs[0].dead_lettered_from.as_deref(), Some("primary"));

        // Pull and nack the job in dlq1 -> MUST NOT route a 2nd hop to dlq2!
        let p_dlq = store
            .pull_work_queue_jobs("dlq1", 1, "w-dlq", None, Some(30_000))
            .unwrap();
        assert_eq!(p_dlq.len(), 1);
        let dead_dlq = store
            .nack_work_queue_job(
                Some("dlq1"),
                &p_dlq[0].job_id,
                Some("w-dlq"),
                Some("dlq fail"),
                None,
                false,
            )
            .unwrap();
        assert_eq!(dead_dlq.status, "dead");
        let (dlq2_jobs, _) = store.list_work_queue_jobs("dlq2", None, 0, 10).unwrap();
        assert!(dlq2_jobs.is_empty(), "1-hop DLQ guard must prevent 2nd hop");

        // Maintenance prunes old expired job and old idempotency key
        let old_ts = UtcDateTime::now()
            .checked_add_days(-2)
            .unwrap()
            .to_rfc3339();
        let (exp_jobs, _) = store
            .list_work_queue_jobs("primary", Some("expired"), 0, 10)
            .unwrap();
        assert_eq!(exp_jobs.len(), 1);
        let mut ej = exp_jobs[0].clone();
        ej.updated_at = old_ts;
        store
            .work_queue_jobs
            .insert(
                format!("primary\0{}", ej.job_id),
                serde_json::to_vec(&ej).unwrap(),
            )
            .unwrap();
        store
            .work_queue_idempotency
            .insert(
                "primary\0expired-idem",
                serde_json::to_vec(&json!({ "job_id": "jq_old", "expires_at_ms": 1 })).unwrap(),
            )
            .unwrap();
        let maint = store.maintain_work_queues().unwrap();
        assert_eq!(maint.pruned_completed, 1);
        assert!(maint.pruned_idem >= 1);

        // SeatScope isolation checks
        assert_eq!(canonical_seat_slug("pane-x3m"), "x3m");
        assert_eq!(canonical_seat_slug("mv48v:wvrg:tq8z:px3m"), "x3m");
        assert_eq!(canonical_seat_slug("run_42:planner"), "run_42-planner");
        assert_ne!(
            canonical_seat_slug("run_alpha:coder"),
            canonical_seat_slug("run_beta:coder")
        );
        assert_eq!(canonical_seat_slug("prod"), "prod");
        assert_eq!(canonical_seat_slug("p123"), "123");
        assert_eq!(canonical_seat_slug("pane-123"), "123");

        let scope_a = SeatScope {
            seat_id: "pane-x3m".into(),
            seat_slug: "x3m".into(),
            run_id: Some("run_99".into()),
        };
        let scope_b = SeatScope {
            seat_id: "pane-y7k".into(),
            seat_slug: "y7k".into(),
            run_id: None,
        };
        assert!(adapter_owns_namespace(&scope_a, "agent:x3m:scratch").is_some());
        assert!(adapter_owns_namespace(&scope_a, "seat.x3m.tasks").is_some());
        assert!(adapter_owns_namespace(&scope_a, "run:run_99:items").is_some());
        assert!(adapter_owns_namespace(&scope_b, "agent:x3m:scratch").is_none());

        let q_own = store
            .create_work_queue(&WorkQueueCreateInput {
                name: "agent:x3m:scratch".into(),
                namespace: Some("agent:x3m".into()),
                owner_seat_id: Some("pane-x3m".into()),
                ..Default::default()
            })
            .unwrap();
        let q_host = store.get_work_queue("primary").unwrap();
        let q_ctrl = store
            .create_work_queue(&WorkQueueCreateInput {
                name: "admin-ctl".into(),
                control_only: Some(true),
                ..Default::default()
            })
            .unwrap();

        assert!(can_adapter_access_queue(&scope_a, &q_own, true));
        assert!(!can_adapter_access_queue(&scope_b, &q_own, false));
        assert!(can_adapter_access_queue(&scope_a, &q_host, false));
        assert!(!can_adapter_access_queue(&scope_a, &q_host, true));
        assert!(!can_adapter_access_queue(&scope_a, &q_ctrl, false));
    }

    #[test]
    fn loop_store_crud_run_log_rolloff_cursors_webhooks_nonces_and_flows() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(dir.path()).unwrap();

        // Native loops CRUD + pause_loops_for_owner_seat
        let lp = store
            .upsert_native_loop(&NativeLoopUpsertInput {
                name: "agent:x3m:poller".into(),
                kind: "adapter_poll".into(),
                owner_seat_id: Some("pane-x3m".into()),
                interval_ms: Some(5_000),
                max_concurrency: Some(99), // clamped to 32
                batch_size: Some(99),      // clamped to 50
                source: LoopSourceConfig {
                    adapter: Some("jira-poller".into()),
                    ..Default::default()
                },
                action: LoopActionConfig {
                    target_queue: Some("agent:x3m:inbox".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        assert_eq!(lp.max_concurrency, 32);
        assert_eq!(lp.batch_size, 50);
        assert!(!lp.paused);

        let paused_n = store.pause_loops_for_owner_seat("mv48v:w:t:px3m").unwrap();
        assert_eq!(paused_n, 1);
        assert!(store.get_native_loop("agent:x3m:poller").unwrap().paused);

        // Run logs roll-off at 200 per loop
        let base_ms = now_epoch_ms();
        for i in 0..205 {
            store
                .record_loop_run_log(&NativeLoopRunLog {
                    run_id: format!("r_{i:04}"),
                    loop_name: lp.name.clone(),
                    loop_id: lp.loop_id.clone(),
                    kind: lp.kind.clone(),
                    origin_machine_id: "m1".into(),
                    started_at: now_rfc3339(),
                    started_at_ms: base_ms + i,
                    ended_at: now_rfc3339(),
                    duration_ms: 12,
                    outcome: "ok".into(),
                    items_in: 1,
                    items_out: 1,
                    jobs_enqueued: 1,
                    jobs_acked: 0,
                    jobs_nacked: 0,
                    error: None,
                    summary: None,
                })
                .unwrap();
        }
        let logs = store
            .list_loop_run_logs(Some("agent:x3m:poller"), 500)
            .unwrap();
        assert_eq!(logs.len(), MAX_LOOP_RUN_LOGS_PER_LOOP);
        assert_eq!(logs[0].run_id, "r_0204");

        // Adapter cursor upsert/get/reset + 32 KiB cap
        let cur = store
            .upsert_adapter_cursor(&AdapterCursorState {
                adapter_name: "jira-poller".into(),
                scope_key: "default".into(),
                cursor: Some("cur_42".into()),
                etag: Some("\"v1\"".into()),
                checkpoint_data: json!({ "page": 3 }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(cur.cursor.as_deref(), Some("cur_42"));
        assert!(
            store
                .get_adapter_cursor("jira-poller", "default")
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .upsert_adapter_cursor(&AdapterCursorState {
                    adapter_name: "jira-poller".into(),
                    scope_key: "default".into(),
                    checkpoint_data: json!({ "big": "x".repeat(MAX_CURSOR_CHECKPOINT_BYTES + 64) }),
                    ..Default::default()
                })
                .is_err()
        );
        assert!(store.reset_adapter_cursor("jira-poller", "default").unwrap());
        assert!(
            store
                .get_adapter_cursor("jira-poller", "default")
                .unwrap()
                .is_none()
        );

        // Webhook CRUD + slug validation + replay nonces
        assert!(
            store
                .upsert_webhook(&WebhookUpsertInput {
                    slug: "-bad-slug".into(),
                    auth_mode: Some("none".into()),
                    ..Default::default()
                })
                .is_err()
        );
        assert!(
            store
                .upsert_webhook(&WebhookUpsertInput {
                    slug: "gh_events".into(),
                    auth_mode: Some("hmac_sha256".into()),
                    secret_name: None, // required when auth_mode != none
                    ..Default::default()
                })
                .is_err()
        );
        let wh = store
            .upsert_webhook(&WebhookUpsertInput {
                slug: "gh_events".into(),
                auth_mode: Some("hmac_sha256".into()),
                auth_format: Some("github".into()),
                secret_name: Some("gh_hook".into()),
                target_queue: Some("tickets".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(wh.slug, "gh_events");
        assert!(
            store
                .check_and_record_webhook_nonce("gh_events", "delivery-1", 60)
                .unwrap()
        );
        assert!(
            !store
                .check_and_record_webhook_nonce("gh_events", "delivery-1", 60)
                .unwrap(),
            "replayed nonce must be rejected"
        );

        // Flow specs CRUD + version bump
        let fl1 = store
            .upsert_flow_spec(&FlowUpsertInput {
                name: "triage-flow".into(),
                manifest: json!({ "version": 1 }),
                managed_queues: vec!["tickets".into()],
                managed_webhooks: vec!["gh_events".into()],
                managed_loops: vec!["agent:x3m:poller".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(fl1.version, 1);
        let fl2 = store
            .upsert_flow_spec(&FlowUpsertInput {
                name: "triage-flow".into(),
                manifest: json!({ "version": 2 }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(fl2.version, 2);
        assert_eq!(fl2.flow_id, fl1.flow_id);
        assert!(store.delete_flow_spec("triage-flow").unwrap());
    }

    #[test]
    fn agent_msg_store_enqueue_idle_poll_deliver_ack_threads_and_maintenance() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(dir.path()).unwrap();

        // Enqueue idle-only message + immediate high-priority message
        let (m_idle, dup1) = store
            .enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "pane-a1".into(),
                    to_target: "mv48v:w:t:px3m".into(),
                    correlation_id: Some("thr-1".into()),
                    subject: Some("Review PR".into()),
                    priority: Some(5),
                    deliver_when_idle: true,
                    idempotency_key: Some("idem-1".into()),
                    text: "Please review PR #42 when idle".into(),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        assert!(!dup1);
        assert_eq!(m_idle.to_target_slug, "x3m");

        // Idempotent duplicate returns existing message
        let (m_dup, dup2) = store
            .enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "pane-a1".into(),
                    to_target: "pane-x3m".into(),
                    idempotency_key: Some("idem-1".into()),
                    text: "duplicate".into(),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        assert!(dup2);
        assert_eq!(m_dup.msg_id, m_idle.msg_id);

        // Reply message inherits thread correlation_id automatically
        let (m_reply, _) = store
            .enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "pane-x3m".into(),
                    to_target: "pane-a1".into(),
                    reply_to: Some(m_idle.msg_id.clone()),
                    priority: Some(20),
                    text: "LGTM!".into(),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        assert_eq!(m_reply.correlation_id.as_deref(), Some("thr-1"));

        // Poll when busy (is_idle=false) skips deliver_when_idle message
        let busy_poll = store
            .poll_pending_agent_messages_for_target(None, "pane-x3m", false, 10)
            .unwrap();
        assert!(busy_poll.is_empty());

        // Poll when idle returns m_idle
        let idle_poll = store
            .poll_pending_agent_messages_for_target(None, "pane-x3m", true, 10)
            .unwrap();
        assert_eq!(idle_poll.len(), 1);
        assert_eq!(idle_poll[0].msg_id, m_idle.msg_id);

        // Deliver & Ack: wrong seat returns Forbidden; right seat succeeds
        let delivered = store
            .mark_agent_message_delivered(&m_idle.msg_id, Some(30_000))
            .unwrap();
        assert_eq!(delivered.status, "delivered");
        assert_eq!(delivered.attempts, 1);

        assert!(matches!(
            store.ack_agent_message(&m_idle.msg_id, Some("pane-other"), None),
            Err(StorageError::Forbidden(_))
        ));
        let acked = store
            .ack_agent_message(
                &m_idle.msg_id,
                Some("pane-x3m"),
                Some(json!({ "ok": true })),
            )
            .unwrap();
        assert_eq!(acked.status, "acked");

        // Thread query returns both messages in chronological order
        let (thread_msgs, total) = store
            .list_agent_messages(None, None, Some("thr-1"), None, 0, 10)
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(thread_msgs[0].msg_id, m_idle.msg_id);
        assert_eq!(thread_msgs[1].msg_id, m_reply.msg_id);

        // Expiring message + stale >72h terminal pruning
        let (m_exp, _) = store
            .enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "pane-a1".into(),
                    to_target: "pane-x3m".into(),
                    ttl_ms: Some(1),
                    text: "ephemeral".into(),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));

        // Backdate acked message > 72h so maintenance prunes it across all 3 keyspaces
        let mut stale = store.get_agent_message(&m_idle.msg_id).unwrap();
        stale.updated_at = UtcDateTime::now()
            .checked_add_days(-5)
            .unwrap()
            .to_rfc3339();
        store
            .agent_messages
            .insert(&stale.msg_id, serde_json::to_vec(&stale).unwrap())
            .unwrap();

        let maint = store.maintain_automation_stores().unwrap();
        assert_eq!(maint.agent_messages.expired, 1);
        assert_eq!(maint.agent_messages.pruned_terminal, 1);
        assert_eq!(store.get_agent_message(&m_exp.msg_id).unwrap().status, "expired");
        assert!(store.get_agent_message(&m_idle.msg_id).is_err());

        // Per-seat active limit (200) for adapter callers returns CapacityExceeded on 201st
        for i in 0..MAX_ACTIVE_AGENT_MESSAGES_PER_SEAT {
            store
                .enqueue_agent_message(
                    &AgentMessageEnqueueInput {
                        from_seat: "pane-spammer".into(),
                        to_target: "pane-x3m".into(),
                        text: format!("msg {i}"),
                        ..Default::default()
                    },
                    true,
                )
                .unwrap();
        }
        assert!(matches!(
            store.enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "pane-spammer".into(),
                    to_target: "pane-x3m".into(),
                    text: "overflow".into(),
                    ..Default::default()
                },
                true,
            ),
            Err(StorageError::CapacityExceeded(_))
        ));

        // Backward-compatibility: legacy JSON without any new fields deserializes cleanly
        let legacy_q: WorkQueueConfig = serde_json::from_value(json!({
            "name": "legacy-q",
            "origin_machine_id": "m1",
            "default_max_attempts": 5,
            "default_visibility_timeout_ms": 30000,
            "backoff_base_ms": 1000,
            "backoff_max_ms": 300000,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        assert_eq!(legacy_q.namespace, "host");
        assert_eq!(legacy_q.completed_retention_ms, DEFAULT_COMPLETED_RETENTION_MS);
        assert_eq!(legacy_q.idempotency_ttl_ms, DEFAULT_IDEMPOTENCY_TTL_MS);
        assert!(!legacy_q.control_only);

        let legacy_adp: ApiAdapterConfig = serde_json::from_value(json!({
            "name": "legacy-adp",
            "origin_machine_id": "m1",
            "protocol": "rest",
            "method": "GET",
            "url": "https://api.example.com/v1",
            "timeout_ms": 15000,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        assert!(legacy_adp.allow_adapter_invoke);
        assert_eq!(legacy_adp.pagination.mode, "none");
        assert!(legacy_adp.redirect.same_origin_only);
    }

    #[test]
    fn security_c2_crates_h3_crates_m1_memory_and_eval_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(dir.path()).unwrap();

        // 1. C2: Cross-run identity isolation & no greedy 'p' stripping or wildcard auth bypass
        assert_ne!(
            canonical_seat_slug("run_alpha:coder"),
            canonical_seat_slug("run_beta:coder")
        );
        assert_eq!(canonical_seat_slug("run_alpha:coder"), "run_alpha-coder");
        assert_eq!(canonical_seat_slug("run_beta:coder"), "run_beta-coder");
        assert_eq!(canonical_seat_slug("prod"), "prod");
        assert_eq!(canonical_seat_slug("planner"), "planner");
        assert_eq!(canonical_seat_slug("p123"), "123");
        assert_eq!(canonical_seat_slug("pane-123"), "123");
        assert_eq!(canonical_seat_slug("mv48v:wvrg:tq8z:px3m"), "x3m");
        assert_eq!(canonical_seat_slug("w:t:px3m"), "x3m");

        assert!(!seat_id_matches(Some("pane-x3m"), ""));
        assert!(!seat_id_matches(Some("pane-x3m"), "all"));
        assert!(!seat_id_matches(Some("pane-x3m"), "ALL"));
        assert!(!seat_id_matches(Some("all"), "all"));
        assert!(!seat_id_matches(Some(""), ""));
        assert!(!seat_id_matches(Some("run_alpha:coder"), "run_beta:coder"));
        assert!(!seat_id_matches(Some("run_alpha:coder"), "coder"));
        assert!(seat_id_matches(Some("run_alpha:coder"), "run_alpha:coder"));
        assert!(!seat_id_matches(Some("prod"), "rod"));
        assert!(seat_id_matches(Some("pane-123"), "p123"));
        assert!(seat_id_matches(Some("pane-x3m"), "mv48v:wvrg:tq8z:px3m"));
        assert!(seat_id_matches(Some("pane-x3m"), "w:t:px3m"));

        // Queue & agent message cross-run isolation
        let q_alpha = store
            .create_work_queue(&WorkQueueCreateInput {
                name: "agent:run_alpha-coder:tasks".into(),
                namespace: Some("agent:run_alpha-coder".into()),
                owner_seat_id: Some("run_alpha:coder".into()),
                ..Default::default()
            })
            .unwrap();
        let scope_alpha = SeatScope {
            seat_id: "run_alpha:coder".into(),
            seat_slug: canonical_seat_slug("run_alpha:coder"),
            run_id: Some("run_alpha".into()),
        };
        let scope_beta = SeatScope {
            seat_id: "run_beta:coder".into(),
            seat_slug: canonical_seat_slug("run_beta:coder"),
            run_id: Some("run_beta".into()),
        };
        let scope_all = SeatScope {
            seat_id: "all".into(),
            seat_slug: "all".into(),
            run_id: None,
        };
        assert!(can_adapter_access_queue(&scope_alpha, &q_alpha, true));
        assert!(!can_adapter_access_queue(&scope_beta, &q_alpha, false));
        assert!(!can_adapter_access_queue(&scope_all, &q_alpha, false));

        let (msg_alpha, _) = store
            .enqueue_agent_message(
                &AgentMessageEnqueueInput {
                    from_seat: "run_alpha:lead".into(),
                    to_target: "run_alpha:coder".into(),
                    text: "secret alpha task".into(),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        assert!(
            store
                .poll_pending_agent_messages_for_target(None, "run_beta:coder", true, 10)
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            store.ack_agent_message(&msg_alpha.msg_id, Some("run_beta:coder"), None),
            Err(StorageError::Forbidden(_))
        ));
        assert!(matches!(
            store.ack_agent_message(&msg_alpha.msg_id, Some("all"), None),
            Err(StorageError::Forbidden(_))
        ));
        assert!(matches!(
            store.ack_agent_message(&msg_alpha.msg_id, Some(""), None),
            Err(StorageError::Forbidden(_))
        ));
        assert!(
            store
                .ack_agent_message(&msg_alpha.msg_id, Some("run_alpha:coder"), None)
                .is_ok()
        );

        // 2. CRATES-H3: lease_token generated on pull, leased_by & lease_token redacted on inspection
        store
            .create_work_queue(&WorkQueueCreateInput {
                name: "sec-lease-q".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .create_work_queue(&WorkQueueCreateInput {
                name: "sec-other-q".into(),
                ..Default::default()
            })
            .unwrap();
        let (pushed_job, _) = store
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "sec-lease-q".into(),
                payload: json!({ "secret": 1 }),
                ..Default::default()
            })
            .unwrap();
        let pulled = store
            .pull_work_queue_jobs("sec-lease-q", 1, "legit-worker-alpha", None, Some(30_000))
            .unwrap();
        assert_eq!(pulled.len(), 1);
        assert_eq!(pulled[0].leased_by.as_deref(), Some("legit-worker-alpha"));
        let lease_tok = pulled[0].lease_token.clone().expect("lease_token set on pull");
        assert!(lease_tok.starts_with("lt_") && lease_tok.len() == 35);

        // Inspection APIs MUST redact leased_by and lease_token
        let inspected = store
            .get_work_queue_job(Some("sec-lease-q"), &pushed_job.job_id)
            .unwrap();
        assert!(inspected.leased_by.is_none());
        assert!(inspected.lease_token.is_none());
        let (listed, _) = store
            .list_work_queue_jobs("sec-lease-q", Some("leased"), 0, 10)
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].leased_by.is_none());
        assert!(listed[0].lease_token.is_none());

        // Wrong worker error MUST NOT leak real leased_by name
        let wrong_worker_err = store
            .ack_work_queue_job(Some("sec-lease-q"), &pushed_job.job_id, Some("eve"), None)
            .unwrap_err()
            .to_string();
        assert!(!wrong_worker_err.contains("legit-worker-alpha"));

        // Non-empty queue_hint mismatch MUST NOT fall back globally to scan other queues
        assert!(matches!(
            store.get_work_queue_job(Some("sec-other-q"), &pushed_job.job_id),
            Err(StorageError::NotFound(_))
        ));
        assert!(matches!(
            store.ack_work_queue_job(
                Some("sec-other-q"),
                &pushed_job.job_id,
                Some("legit-worker-alpha"),
                None,
            ),
            Err(StorageError::NotFound(_))
        ));

        // Token-verified heartbeat & ack reject forged token and accept real token
        assert!(
            store
                .heartbeat_work_queue_job_with_token(
                    Some("sec-lease-q"),
                    &pushed_job.job_id,
                    Some("legit-worker-alpha"),
                    Some("lt_00000000000000000000000000000000"),
                    Some(10_000),
                )
                .is_err()
        );
        assert!(
            store
                .heartbeat_work_queue_job_with_token(
                    Some("sec-lease-q"),
                    &pushed_job.job_id,
                    Some("legit-worker-alpha"),
                    Some(&lease_tok),
                    Some(10_000),
                )
                .is_ok()
        );
        assert!(
            store
                .ack_work_queue_job_with_token(
                    Some("sec-lease-q"),
                    &pushed_job.job_id,
                    Some("legit-worker-alpha"),
                    Some("wrong-tok"),
                    None,
                )
                .is_err()
        );
        let acked = store
            .ack_work_queue_job_with_token(
                Some("sec-lease-q"),
                &pushed_job.job_id,
                Some("legit-worker-alpha"),
                Some(&lease_tok),
                Some(json!({ "ok": true })),
            )
            .unwrap();
        assert_eq!(acked.status, "completed");
        assert!(acked.lease_token.is_none());

        // 3. CRATES-M1: job_type validation
        for bad_type in ["", "   ", "bad\0type", "bad\ntype", &"A".repeat(MAX_JOB_TYPE_BYTES + 1)] {
            assert!(
                store
                    .push_work_queue_job(&WorkQueuePushInput {
                        queue: "sec-lease-q".into(),
                        job_type: Some(bad_type.to_string()),
                        payload: json!({}),
                        ..Default::default()
                    })
                    .is_err(),
                "expected invalid job_type to fail: {bad_type:?}"
            );
        }

        // 4. Memory scopes ("seat", "run") and upper bounds
        assert!(MEMORY_SCOPES.contains(&"seat"));
        assert!(MEMORY_SCOPES.contains(&"run"));
        let seat_mem = store
            .upsert_memory(MemoryInput {
                scope: "seat".into(),
                scope_key: "run_alpha:coder".into(),
                category: "semantic".into(),
                title: "seat note".into(),
                content: "Adapter seat memory works".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(seat_mem.scope, "seat");
        let run_mem = store
            .upsert_memory(MemoryInput {
                scope: "run".into(),
                scope_key: "run_alpha".into(),
                category: "episodic".into(),
                title: "run note".into(),
                content: "Adapter run memory works".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(run_mem.scope, "run");
        assert!(
            store
                .upsert_memory(MemoryInput {
                    scope: "seat".into(),
                    scope_key: "run_alpha:coder".into(),
                    title: "too-big".into(),
                    content: "x".repeat(MAX_MEMORY_CONTENT_BYTES + 1),
                    ..Default::default()
                })
                .is_err()
        );
        assert!(
            store
                .upsert_memory(MemoryInput {
                    scope: "seat".into(),
                    scope_key: "run_alpha:coder".into(),
                    title: "t".repeat(MAX_MEMORY_TITLE_BYTES + 1),
                    content: "ok".into(),
                    ..Default::default()
                })
                .is_err()
        );

        // 5. Eval dataset item bounds
        assert!(
            store
                .create_eval_dataset(&EvalDatasetCreateInput {
                    name: "n".repeat(MAX_DATASET_NAME_BYTES + 1),
                    ..Default::default()
                })
                .is_err()
        );
        let ds = store
            .create_eval_dataset(&EvalDatasetCreateInput {
                name: "bounds-ds".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(
            store
                .add_eval_dataset_items(
                    &ds.dataset_id,
                    &[EvalDatasetItemInput {
                        input: "x".repeat(MAX_DATASET_ITEM_FIELD_BYTES + 1),
                        ..Default::default()
                    }],
                )
                .is_err()
        );
        assert_eq!(store.get_eval_dataset(&ds.dataset_id).unwrap().item_count, 0);
    }
}
