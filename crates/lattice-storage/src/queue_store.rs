use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use fjall::{Database, Keyspace};
use lattice_core::utc::UtcDateTime;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{StorageError, decode_ks_all, decode_ks_prefix};

/// Hard maximum size for a single queued job payload (2 MiB) to protect embedded Fjall from DoS bloat.
pub const MAX_WORK_QUEUE_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
/// Hard maximum byte length for `WorkQueueJob::job_type`.
pub const MAX_JOB_TYPE_BYTES: usize = 128;
/// Hard ceiling on configured queue `max_depth`.
pub const MAX_QUEUE_DEPTH_HARD_CAP: usize = 100_000;
/// Default retention window for completed/expired jobs (24 hours).
pub const DEFAULT_COMPLETED_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default TTL for idempotency keys (24 hours).
pub const DEFAULT_IDEMPOTENCY_TTL_MS: u64 = 24 * 3_600_000;
/// Maximum number of private queues a single agent seat may own.
pub const MAX_QUEUES_PER_SEAT: usize = 16;
/// Default logical lane name when no explicit lane is provided.
pub const DEFAULT_LANE_NAME: &str = "default";

const MIN_TTL_MS: u64 = 1_000;
const MAX_TTL_MS: u64 = 30 * 86_400_000;
const MIN_RETENTION_MS: u64 = 60_000;
const MAX_RETENTION_MS: u64 = 7 * 86_400_000;

/// Per-queue in-memory round-robin lane cursor (`queue_name -> last_selected_lane`).
static LANE_RR_CURSORS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

/// Bounded in-memory `job_id -> queue_name` index for O(1) `find_job` lookups without `queue_hint`.
/// Always verified via `ks_jobs.get(...)` before use so stale entries never cause false hits.
const MAX_JOB_QUEUE_INDEX_ENTRIES: usize = 65_536;
static JOB_QUEUE_INDEX: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn index_job_queue(job_id: &str, queue: &str) {
    let map = JOB_QUEUE_INDEX.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        if guard.len() >= MAX_JOB_QUEUE_INDEX_ENTRIES && !guard.contains_key(job_id) {
            guard.clear();
        }
        guard.insert(job_id.to_string(), queue.to_string());
    }
}

fn lookup_indexed_job_queue(job_id: &str) -> Option<String> {
    let map = JOB_QUEUE_INDEX.get()?;
    map.lock().ok()?.get(job_id).cloned()
}

/// Minimal deserialization projection for `push_job` `max_depth` checks so Serde skips
/// multi-MB `payload`, `metadata`, and `result` fields with zero heap allocation.
#[derive(Deserialize)]
struct JobCountMeta {
    status: String,
    #[serde(default)]
    expires_at_ms: Option<i64>,
}

pub fn default_lane_name() -> String {
    DEFAULT_LANE_NAME.to_string()
}

fn default_pull_strategy() -> String {
    "priority".to_string()
}

/// Validates a dynamic queue lane name (`[a-zA-Z0-9._:-]{1,48}`).
pub fn normalize_lane_name(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidInput(
            "lane name cannot be empty".into(),
        ));
    }
    if trimmed.len() > 48 {
        return Err(StorageError::InvalidInput(
            "lane name cannot exceed 48 characters".into(),
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid lane name '{raw}': allowed characters are a-z, A-Z, 0-9, '.', '_', ':', '-'"
        )));
    }
    Ok(trimmed.to_string())
}

/// Normalizes an optional lane name, defaulting `None` or empty strings to `"default"`.
pub fn normalize_lane_opt(raw: Option<&str>) -> Result<String, StorageError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => normalize_lane_name(s),
        None => Ok(default_lane_name()),
    }
}

/// Validates a multi-lane pull strategy (`"priority"`, `"round_robin"`, or `"strict"`).
pub fn normalize_pull_strategy(raw: Option<&str>) -> Result<String, StorageError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok("priority".to_string()),
        Some(s) => match s.to_ascii_lowercase().as_str() {
            "priority" => Ok("priority".to_string()),
            "strict" => Ok("strict".to_string()),
            "round_robin" | "round-robin" => Ok("round_robin".to_string()),
            _ => Err(StorageError::InvalidInput(format!(
                "invalid pull strategy '{s}': expected 'priority', 'round_robin', or 'strict'"
            ))),
        },
    }
}

fn default_completed_retention_ms() -> u64 {
    DEFAULT_COMPLETED_RETENTION_MS
}

fn default_idempotency_ttl_ms() -> u64 {
    DEFAULT_IDEMPOTENCY_TTL_MS
}

fn default_namespace() -> String {
    "host".to_string()
}

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Validates an optional queue `job_type`:
/// - `None` defaults to `"default"`.
/// - `Some(raw)` rejects empty/whitespace-only values, NUL/ASCII control characters, or lengths `> 128` bytes.
pub fn normalize_job_type(raw: Option<&str>) -> Result<String, StorageError> {
    let Some(s) = raw else {
        return Ok("default".to_string());
    };
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(StorageError::InvalidInput(
            "job_type cannot contain NUL or control characters".into(),
        ));
    }
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidInput(
            "job_type cannot be empty".into(),
        ));
    }
    if trimmed.len() > MAX_JOB_TYPE_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "job_type exceeds maximum length of {MAX_JOB_TYPE_BYTES} bytes"
        )));
    }
    Ok(trimmed.to_string())
}

pub fn normalize_queue_name(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidInput(
            "queue name cannot be empty".into(),
        ));
    }
    if trimmed.len() > 96 {
        return Err(StorageError::InvalidInput(
            "queue name cannot exceed 96 characters".into(),
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid queue name '{raw}': allowed characters are a-z, 0-9, '-', '_', '.', ':'"
        )));
    }
    Ok(trimmed)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatScope {
    pub seat_id: String,
    pub seat_slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// Returns `true` when colon-separated lowercase segments represent an interactive pane address:
/// either 4-segment `m<id>:w<id>:t<id>:p<id>` / `...:pane-<id>` or 3-segment `w<id>:t<id>:p<id>`.
pub(crate) fn is_interactive_pane_address(segs: &[&str]) -> bool {
    let is_addr_token = |s: &str, prefix: char| -> bool {
        !s.is_empty()
            && s.starts_with(prefix)
            && s.chars().all(|c| c.is_ascii_alphanumeric())
    };
    let is_pane_seg = |p: &str| -> bool {
        p.strip_prefix("pane-").is_some_and(|r| !r.is_empty())
            || (p.len() >= 2
                && p.len() <= 10
                && p.starts_with('p')
                && p[1..].chars().all(|c| c.is_ascii_alphanumeric()))
    };
    match segs {
        [m, w, t, p] => {
            is_addr_token(m, 'm')
                && is_addr_token(w, 'w')
                && is_addr_token(t, 't')
                && is_pane_seg(p)
        }
        [w, t, p] => is_addr_token(w, 'w') && is_addr_token(t, 't') && is_pane_seg(p),
        _ => false,
    }
}

/// Strips `pane-` or a real short pane-ID `p<id>` prefix (e.g. `p123`, `px3m`, or the pane tail
/// of an interactive `m:w:t:p<id>` address) without mangling ordinary words like `"prod"` or `"planner"`.
pub(crate) fn strip_pane_alias(token: &str, from_pane_address: bool) -> &str {
    if let Some(rest) = token.strip_prefix("pane-")
        && !rest.is_empty()
    {
        return rest;
    }
    if token.len() >= 2
        && token.starts_with('p')
        && token[1..].chars().all(|c| c.is_ascii_alphanumeric())
        && (from_pane_address
            || (token.len() <= 8 && token[1..].chars().any(|c| c.is_ascii_digit())))
    {
        return &token[1..];
    }
    token
}

/// Derives a canonical lowercase `[a-z0-9_-]` slug from any seat / pane identifier.
/// Interactive pane addresses (`pane-x3m`, `mv48v:wvrg:tq8z:px3m`, `w:t:px3m`, `px3m`)
/// collapse to the pane ID (`x3m`), while run-scoped seats (`run_alpha:coder`, `run_beta:coder`)
/// preserve their run prefix (`run_alpha-coder`, `run_beta-coder`) so runs never collide.
pub fn canonical_seat_slug(seat_id: &str) -> String {
    let low = seat_id.trim().to_ascii_lowercase();
    if low.is_empty() {
        return String::new();
    }
    let stripped: &str = if low.contains(':') {
        let segs: Vec<&str> = low.split(':').collect();
        if is_interactive_pane_address(&segs) {
            strip_pane_alias(segs[segs.len() - 1], true)
        } else {
            &low
        }
    } else {
        strip_pane_alias(&low, false)
    };
    let mut out = String::with_capacity(stripped.len());
    let mut prev_dash = false;
    for c in stripped.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Checks whether a resource name (`queue`, `loop`, `flow`) falls within a seat's owned namespace.
/// Recognizes `agent:<slug>:*`, `seat.<slug>.*`, and `run:<run_id>:*`.
/// Returns `Some(canonical_namespace)` if owned, or `None` otherwise.
pub fn adapter_owns_namespace(scope: &SeatScope, name: &str) -> Option<String> {
    let low = name.trim().to_ascii_lowercase();
    if low.is_empty() {
        return None;
    }
    let slug = if !scope.seat_slug.trim().is_empty() {
        canonical_seat_slug(&scope.seat_slug)
    } else {
        canonical_seat_slug(&scope.seat_id)
    };
    if !slug.is_empty() {
        let agent_pfx = format!("agent:{slug}:");
        if let Some(rest) = low.strip_prefix(&agent_pfx)
            && !rest.is_empty()
        {
            return Some(format!("agent:{slug}"));
        }
        let seat_pfx = format!("seat.{slug}.");
        if let Some(rest) = low.strip_prefix(&seat_pfx)
            && !rest.is_empty()
        {
            return Some(format!("agent:{slug}"));
        }
    }
    if let Some(ref rid) = scope.run_id {
        let rid_low = rid.trim().to_ascii_lowercase();
        if !rid_low.is_empty() {
            let run_pfx = format!("run:{rid_low}:");
            if let Some(rest) = low.strip_prefix(&run_pfx)
                && !rest.is_empty()
            {
                return Some(format!("run:{rid_low}"));
            }
        }
    }
    None
}

/// Evaluates whether an agent/adapter seat is permitted to operate on a queue.
/// - `control_only` queues are NEVER accessible to adapter seats.
/// - Another seat's private queue (`owner_seat_id` mismatch or another seat/run namespace) is denied.
/// - Own queues (matching `owner_seat_id` or owned namespace) allow both data and admin ops.
/// - Shared `"host"` queues allow data ops (`admin_op == false`) and deny admin ops (`admin_op == true`).
pub fn can_adapter_access_queue(
    scope: &SeatScope,
    cfg: &WorkQueueConfig,
    admin_op: bool,
) -> bool {
    if cfg.control_only {
        return false;
    }
    let scope_slug = if !scope.seat_slug.trim().is_empty() {
        canonical_seat_slug(&scope.seat_slug)
    } else {
        canonical_seat_slug(&scope.seat_id)
    };

    if let Some(ref owner) = cfg.owner_seat_id {
        let scope_id = scope.seat_id.trim();
        if scope_id.is_empty() || scope_id.eq_ignore_ascii_case("all") {
            return false;
        }
        let is_owner = crate::seat_id_matches(Some(owner.as_str()), scope_id)
            || (!scope_slug.is_empty()
                && !scope_slug.eq_ignore_ascii_case("all")
                && canonical_seat_slug(owner) == scope_slug);
        return is_owner;
    }

    if adapter_owns_namespace(scope, &cfg.name).is_some() {
        return true;
    }

    let low_name = cfg.name.trim().to_ascii_lowercase();
    let foreign_scoped_name = low_name.starts_with("agent:")
        || low_name.starts_with("seat.")
        || low_name.starts_with("run:");
    let ns_low = cfg.namespace.trim().to_ascii_lowercase();
    let is_host_ns = ns_low.is_empty() || ns_low == "host";
    if foreign_scoped_name || !is_host_ns {
        return false;
    }

    !admin_op
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkQueueConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub origin_machine_id: String,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused_lanes: Vec<String>,
    pub default_max_attempts: u32,
    pub default_visibility_timeout_ms: u64,
    pub backoff_base_ms: u64,
    pub backoff_max_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_ttl_ms: Option<u64>,
    #[serde(default = "default_completed_retention_ms")]
    pub completed_retention_ms: u64,
    #[serde(default = "default_idempotency_ttl_ms")]
    pub idempotency_ttl_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dead_letter_queue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dlq_alert_target: Option<String>,
    #[serde(default = "default_namespace")]
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_seat_id: Option<String>,
    #[serde(default)]
    pub control_only: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkQueueCreateInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default_max_attempts: Option<u32>,
    #[serde(default)]
    pub default_visibility_timeout_ms: Option<u64>,
    #[serde(default)]
    pub backoff_base_ms: Option<u64>,
    #[serde(default)]
    pub backoff_max_ms: Option<u64>,
    #[serde(default)]
    pub max_depth: Option<usize>,
    #[serde(default)]
    pub default_ttl_ms: Option<u64>,
    #[serde(default)]
    pub completed_retention_ms: Option<u64>,
    #[serde(default)]
    pub idempotency_ttl_ms: Option<u64>,
    #[serde(default)]
    pub dead_letter_queue: Option<String>,
    #[serde(default)]
    pub dlq_alert_target: Option<String>,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub owner_seat_id: Option<String>,
    #[serde(default)]
    pub control_only: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkQueueJob {
    pub job_id: String,
    pub queue: String,
    #[serde(default = "default_lane_name")]
    pub lane: String,
    pub job_type: String,
    pub origin_machine_id: String,
    pub payload: Value,
    /// `"pending"` | `"leased"` | `"completed"` | `"dead"` | `"expired"`
    pub status: String,
    /// Higher priority dequeued first (`-100..=100`, default `0`).
    pub priority: i32,
    pub attempts: u32,
    pub max_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Earliest Unix epoch ms when this job is eligible for `pull`.
    pub run_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leased_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leased_by_machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dead_lettered_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub metadata: Value,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
}

impl WorkQueueJob {
    /// Returns a sanitized public inspection view of the job with `leased_by` and `lease_token`
    /// redacted so non-holding observers (`queue.job.get`, `queue.job.list`, `queue.peek`)
    /// cannot learn or hijack active lease credentials.
    pub fn redacted_for_inspection(mut self) -> Self {
        self.leased_by = None;
        self.lease_token = None;
        self
    }
}

fn generate_lease_token() -> Result<String, StorageError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes).map_err(|_| {
        StorageError::InvalidInput("failed to generate cryptographic lease token".into())
    })?;
    let mut out = String::with_capacity(3 + bytes.len() * 2);
    out.push_str("lt_");
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkQueuePushInput {
    pub queue: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(default)]
    pub job_type: Option<String>,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub delay_ms: Option<u64>,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    #[serde(default)]
    pub max_attempts: Option<u32>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub origin_machine_id: Option<String>,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaneStats {
    pub ready: usize,
    pub leased: usize,
    pub delayed: usize,
    pub dead: usize,
    pub completed: usize,
    #[serde(default)]
    pub expired: usize,
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkQueuePullOptions {
    /// Lanes to pull from. Empty means all non-paused lanes in the queue.
    #[serde(default)]
    pub lanes: Vec<String>,
    /// `"priority"` (default), `"strict"` (drain lanes in listed order), or `"round_robin"` (fair rotation across active lanes).
    #[serde(default = "default_pull_strategy")]
    pub strategy: String,
}

impl Default for WorkQueuePullOptions {
    fn default() -> Self {
        Self {
            lanes: Vec::new(),
            strategy: default_pull_strategy(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkQueueStats {
    pub queue: String,
    pub origin_machine_id: String,
    pub paused: bool,
    pub ready: usize,
    pub delayed: usize,
    pub leased: usize,
    pub completed: usize,
    pub dead: usize,
    #[serde(default)]
    pub expired: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<usize>,
    pub total: usize,
    #[serde(default)]
    pub lanes: BTreeMap<String, LaneStats>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueueMaintenanceReport {
    pub reclaimed: usize,
    pub expired: usize,
    pub pruned_completed: usize,
    pub pruned_idem: usize,
    pub dlq_routed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IdempotencyEntry {
    job_id: String,
    expires_at_ms: i64,
}

fn decode_idempotency_entry(bytes: &[u8]) -> Option<(String, Option<i64>)> {
    if let Ok(entry) = serde_json::from_slice::<IdempotencyEntry>(bytes) {
        return Some((entry.job_id, Some(entry.expires_at_ms)));
    }
    std::str::from_utf8(bytes)
        .ok()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| (s.to_string(), None))
}

fn job_key(queue: &str, job_id: &str) -> String {
    format!("{queue}\0{job_id}")
}

fn idem_key(queue: &str, key: &str) -> String {
    format!("{queue}\0{key}")
}

fn normalize_namespace(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok("host".to_string());
    }
    if trimmed.len() > 96
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid queue namespace '{raw}'"
        )));
    }
    Ok(trimmed)
}

fn build_dlq_job(
    source_cfg: &WorkQueueConfig,
    dlq_cfg: &WorkQueueConfig,
    orig: &WorkQueueJob,
    now_ms: i64,
    now_rfc: &str,
) -> WorkQueueJob {
    let mut meta = orig.metadata.clone();
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("dead_lettered_from".into(), json!(source_cfg.name));
        obj.insert("original_job_id".into(), json!(orig.job_id));
    }
    let expires_at_ms = dlq_cfg
        .default_ttl_ms
        .map(|ttl| now_ms.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX)));
    WorkQueueJob {
        job_id: format!("jq_{}", Uuid::now_v7().simple()),
        queue: dlq_cfg.name.clone(),
        lane: orig.lane.clone(),
        job_type: orig.job_type.clone(),
        origin_machine_id: orig.origin_machine_id.clone(),
        payload: orig.payload.clone(),
        status: "pending".to_string(),
        priority: orig.priority,
        attempts: 0,
        max_attempts: dlq_cfg.default_max_attempts,
        idempotency_key: None,
        run_at_ms: now_ms,
        leased_by: None,
        lease_token: None,
        leased_by_machine_id: None,
        lease_expires_at_ms: None,
        expires_at_ms,
        dead_lettered_from: Some(source_cfg.name.clone()),
        result: None,
        last_error: orig.last_error.clone(),
        metadata: meta,
        created_at: now_rfc.to_string(),
        updated_at: now_rfc.to_string(),
        completed_at: None,
    }
}

pub fn create_or_update_queue(
    ks_queues: &Keyspace,
    default_machine_id: &str,
    input: &WorkQueueCreateInput,
) -> Result<WorkQueueConfig, StorageError> {
    let name = normalize_queue_name(&input.name)?;
    let existing = ks_queues
        .get(&name)?
        .and_then(|b| serde_json::from_slice::<WorkQueueConfig>(&b).ok());

    let max_depth = match input.max_depth {
        Some(0) => {
            return Err(StorageError::InvalidInput(
                "queue max_depth must be >= 1".into(),
            ));
        }
        Some(n) => Some(n.min(MAX_QUEUE_DEPTH_HARD_CAP)),
        None => existing.as_ref().and_then(|e| e.max_depth),
    };

    let default_ttl_ms = match input.default_ttl_ms {
        Some(t) => Some(t.clamp(MIN_TTL_MS, MAX_TTL_MS)),
        None => existing.as_ref().and_then(|e| e.default_ttl_ms),
    };

    let completed_retention_ms = input
        .completed_retention_ms
        .or_else(|| existing.as_ref().map(|e| e.completed_retention_ms))
        .unwrap_or(DEFAULT_COMPLETED_RETENTION_MS)
        .clamp(MIN_RETENTION_MS, MAX_RETENTION_MS);

    let idempotency_ttl_ms = input
        .idempotency_ttl_ms
        .or_else(|| existing.as_ref().map(|e| e.idempotency_ttl_ms))
        .unwrap_or(DEFAULT_IDEMPOTENCY_TTL_MS)
        .clamp(MIN_RETENTION_MS, MAX_RETENTION_MS);

    let dead_letter_queue = match input.dead_letter_queue.as_deref() {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let norm = normalize_queue_name(raw)?;
            if norm == name {
                return Err(StorageError::InvalidInput(format!(
                    "dead_letter_queue cannot be the queue itself ('{name}')"
                )));
            }
            Some(norm)
        }
        None => existing.as_ref().and_then(|e| e.dead_letter_queue.clone()),
    };

    let dlq_alert_target = match input.dlq_alert_target.as_deref() {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let t = raw.trim();
            if t.len() > 128 || t.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(StorageError::InvalidInput(
                    "invalid dlq_alert_target".into(),
                ));
            }
            Some(t.to_string())
        }
        None => existing.as_ref().and_then(|e| e.dlq_alert_target.clone()),
    };

    let namespace = match input.namespace.as_deref() {
        Some(raw) => normalize_namespace(raw)?,
        None => existing
            .as_ref()
            .map(|e| e.namespace.clone())
            .unwrap_or_else(default_namespace),
    };

    let owner_seat_id = match input.owner_seat_id.as_deref() {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let t = raw.trim();
            if t.len() > 128 || t.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(StorageError::InvalidInput("invalid owner_seat_id".into()));
            }
            Some(t.to_string())
        }
        None => existing.as_ref().and_then(|e| e.owner_seat_id.clone()),
    };

    let control_only = input
        .control_only
        .or_else(|| existing.as_ref().map(|e| e.control_only))
        .unwrap_or(false);

    let now = now_rfc3339();
    let cfg = WorkQueueConfig {
        name: name.clone(),
        description: if !input.description.trim().is_empty() {
            input.description.trim().to_string()
        } else {
            existing
                .as_ref()
                .map(|e| e.description.clone())
                .unwrap_or_default()
        },
        origin_machine_id: existing
            .as_ref()
            .map(|e| e.origin_machine_id.clone())
            .unwrap_or_else(|| default_machine_id.to_string()),
        paused: existing.as_ref().map(|e| e.paused).unwrap_or(false),
        paused_lanes: existing
            .as_ref()
            .map(|e| e.paused_lanes.clone())
            .unwrap_or_default(),
        default_max_attempts: input
            .default_max_attempts
            .or_else(|| existing.as_ref().map(|e| e.default_max_attempts))
            .unwrap_or(5)
            .clamp(1, 50),
        default_visibility_timeout_ms: input
            .default_visibility_timeout_ms
            .or_else(|| existing.as_ref().map(|e| e.default_visibility_timeout_ms))
            .unwrap_or(30_000)
            .clamp(1_000, 3_600_000),
        backoff_base_ms: input
            .backoff_base_ms
            .or_else(|| existing.as_ref().map(|e| e.backoff_base_ms))
            .unwrap_or(1_000)
            .clamp(100, 600_000),
        backoff_max_ms: input
            .backoff_max_ms
            .or_else(|| existing.as_ref().map(|e| e.backoff_max_ms))
            .unwrap_or(300_000)
            .clamp(1_000, 86_400_000),
        max_depth,
        default_ttl_ms,
        completed_retention_ms,
        idempotency_ttl_ms,
        dead_letter_queue,
        dlq_alert_target,
        namespace,
        owner_seat_id,
        control_only,
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    ks_queues.insert(&cfg.name, serde_json::to_vec(&cfg)?)?;
    Ok(cfg)
}

pub fn ensure_queue(
    ks_queues: &Keyspace,
    default_machine_id: &str,
    queue_name: &str,
) -> Result<WorkQueueConfig, StorageError> {
    let name = normalize_queue_name(queue_name)?;
    if let Some(bytes) = ks_queues.get(&name)? {
        return Ok(serde_json::from_slice(&bytes)?);
    }
    create_or_update_queue(
        ks_queues,
        default_machine_id,
        &WorkQueueCreateInput {
            name,
            ..Default::default()
        },
    )
}

pub fn get_queue(ks_queues: &Keyspace, queue_name: &str) -> Result<WorkQueueConfig, StorageError> {
    let name = normalize_queue_name(queue_name)?;
    let Some(bytes) = ks_queues.get(&name)? else {
        return Err(StorageError::NotFound(format!("queue '{name}' not found")));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_queues(ks_queues: &Keyspace) -> Result<Vec<WorkQueueConfig>, StorageError> {
    let mut rows = decode_ks_all::<WorkQueueConfig>(ks_queues)?;
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

pub fn set_queue_paused(
    ks_queues: &Keyspace,
    queue_name: &str,
    paused: bool,
) -> Result<WorkQueueConfig, StorageError> {
    let mut cfg = get_queue(ks_queues, queue_name)?;
    cfg.paused = paused;
    cfg.updated_at = now_rfc3339();
    ks_queues.insert(&cfg.name, serde_json::to_vec(&cfg)?)?;
    Ok(cfg)
}

/// Pauses or resumes a single lane within `queue_name` without affecting other lanes.
pub fn set_queue_lane_paused(
    ks_queues: &Keyspace,
    queue_name: &str,
    lane: &str,
    paused: bool,
) -> Result<WorkQueueConfig, StorageError> {
    let norm_lane = normalize_lane_name(lane)?;
    let mut cfg = get_queue(ks_queues, queue_name)?;
    if paused {
        if !cfg.paused_lanes.iter().any(|l| l == &norm_lane) {
            cfg.paused_lanes.push(norm_lane);
            cfg.paused_lanes.sort();
        }
    } else {
        cfg.paused_lanes.retain(|l| l != &norm_lane);
    }
    cfg.updated_at = now_rfc3339();
    ks_queues.insert(&cfg.name, serde_json::to_vec(&cfg)?)?;
    Ok(cfg)
}

pub fn pause_queue_lane(
    ks_queues: &Keyspace,
    queue_name: &str,
    lane: &str,
) -> Result<WorkQueueConfig, StorageError> {
    set_queue_lane_paused(ks_queues, queue_name, lane, true)
}

pub fn resume_queue_lane(
    ks_queues: &Keyspace,
    queue_name: &str,
    lane: &str,
) -> Result<WorkQueueConfig, StorageError> {
    set_queue_lane_paused(ks_queues, queue_name, lane, false)
}

pub fn purge_queue(
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    ks_idem: &Keyspace,
    queue_name: &str,
    status_filter: Option<&str>,
) -> Result<usize, StorageError> {
    let name = normalize_queue_name(queue_name)?;
    let _ = get_queue(ks_queues, &name)?;
    let prefix = format!("{name}\0");
    let mut removed = 0usize;
    let jobs = decode_ks_prefix::<WorkQueueJob>(ks_jobs, &prefix)?;
    for job in jobs {
        if let Some(sf) = status_filter
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
            && !job.status.eq_ignore_ascii_case(sf)
        {
            continue;
        }
        ks_jobs.remove(job_key(&name, &job.job_id))?;
        if let Some(ref ik) = job.idempotency_key {
            let _ = ks_idem.remove(idem_key(&name, ik));
        }
        removed += 1;
    }
    Ok(removed)
}

pub fn delete_queue(
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    ks_idem: &Keyspace,
    queue_name: &str,
) -> Result<bool, StorageError> {
    let name = normalize_queue_name(queue_name)?;
    if ks_queues.get(&name)?.is_none() {
        return Ok(false);
    }
    let _ = purge_queue(ks_queues, ks_jobs, ks_idem, &name, None)?;
    ks_queues.remove(&name)?;
    Ok(true)
}

/// Pushes a job onto a named queue (auto-creating the queue if needed).
/// Uses atomic `db.batch()` across `work_queue_jobs` + `work_queue_idempotency`, enforces
/// `max_depth` backpressure (`StorageError::CapacityExceeded`), and honors O(1)
/// `idempotency_key` deduplication (supporting both JSON `IdempotencyEntry` and legacy plain-string entries).
pub fn push_job(
    db: &Database,
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    ks_idem: &Keyspace,
    default_machine_id: &str,
    input: &WorkQueuePushInput,
) -> Result<(WorkQueueJob, bool), StorageError> {
    let cfg = ensure_queue(ks_queues, default_machine_id, &input.queue)?;
    let lane = normalize_lane_opt(input.lane.as_deref())?;
    let now_ms = now_epoch_ms();
    let idem = input
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if let Some(ref ik) = idem
        && ik.len() > 256
    {
        return Err(StorageError::InvalidInput(
            "idempotency_key exceeds maximum length of 256 bytes".into(),
        ));
    }

    if let Some(ref ik) = idem
        && let Some(raw_bytes) = ks_idem.get(idem_key(&cfg.name, ik))?
        && let Some((existing_id, exp_opt)) = decode_idempotency_entry(&raw_bytes)
        && exp_opt.is_none_or(|exp| exp > now_ms)
        && let Some(job_bytes) = ks_jobs.get(job_key(&cfg.name, &existing_id))?
        && let Ok(existing_job) = serde_json::from_slice::<WorkQueueJob>(&job_bytes)
    {
        index_job_queue(&existing_job.job_id, &cfg.name);
        return Ok((existing_job, true));
    }

    if let Some(max_d) = cfg.max_depth {
        let prefix = format!("{}\0", cfg.name);
        let mut active_count = 0usize;
        for guard in ks_jobs.prefix(&prefix) {
            let (_, v) = guard.into_inner()?;
            if let Ok(meta) = serde_json::from_slice::<JobCountMeta>(&v)
                && matches!(meta.status.as_str(), "pending" | "leased")
                && meta.expires_at_ms.is_none_or(|exp| exp > now_ms)
            {
                active_count += 1;
                if active_count >= max_d {
                    return Err(StorageError::CapacityExceeded(format!(
                        "queue '{}' reached max_depth of {max_d} active jobs",
                        cfg.name
                    )));
                }
            }
        }
    }

    const MAX_QUEUE_DELAY_MS: u64 = 30 * 86_400_000; // 30 days
    const MAX_QUEUE_METADATA_BYTES: usize = 64 * 1024;
    let clamped_delay = input.delay_ms.unwrap_or(0).min(MAX_QUEUE_DELAY_MS);
    let run_at_ms = now_ms.saturating_add(i64::try_from(clamped_delay).unwrap_or(i64::MAX));
    let eff_ttl_ms = input
        .ttl_ms
        .map(|t| t.clamp(1, MAX_TTL_MS))
        .or(cfg.default_ttl_ms);
    let expires_at_ms =
        eff_ttl_ms.map(|ttl| now_ms.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX)));

    let now = now_rfc3339();
    let payload_val = if input.payload.is_null() {
        json!({})
    } else {
        input.payload.clone()
    };
    if serde_json::to_vec(&payload_val)?.len() > MAX_WORK_QUEUE_PAYLOAD_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "queue job payload exceeds maximum size of {} bytes",
            MAX_WORK_QUEUE_PAYLOAD_BYTES
        )));
    }
    let metadata_val = if input.metadata.is_null() {
        json!({})
    } else {
        input.metadata.clone()
    };
    if serde_json::to_vec(&metadata_val)?.len() > MAX_QUEUE_METADATA_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "queue job metadata exceeds maximum size of {MAX_QUEUE_METADATA_BYTES} bytes"
        )));
    }
    let job_type = normalize_job_type(input.job_type.as_deref())?;
    let job = WorkQueueJob {
        job_id: format!("jq_{}", Uuid::now_v7().simple()),
        queue: cfg.name.clone(),
        lane,
        job_type,
        origin_machine_id: input
            .origin_machine_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_machine_id)
            .to_string(),
        payload: payload_val,
        status: "pending".to_string(),
        priority: input.priority.unwrap_or(0).clamp(-100, 100),
        attempts: 0,
        max_attempts: input
            .max_attempts
            .unwrap_or(cfg.default_max_attempts)
            .clamp(1, 50),
        idempotency_key: idem.clone(),
        run_at_ms,
        leased_by: None,
        lease_token: None,
        leased_by_machine_id: None,
        lease_expires_at_ms: None,
        expires_at_ms,
        dead_lettered_from: None,
        result: None,
        last_error: None,
        metadata: metadata_val,
        created_at: now.clone(),
        updated_at: now,
        completed_at: None,
    };

    let mut batch = db.batch();
    batch.insert(
        ks_jobs,
        job_key(&cfg.name, &job.job_id),
        serde_json::to_vec(&job)?,
    );
    if let Some(ref ik) = idem {
        let entry = IdempotencyEntry {
            job_id: job.job_id.clone(),
            expires_at_ms: now_ms
                .saturating_add(i64::try_from(cfg.idempotency_ttl_ms).unwrap_or(i64::MAX)),
        };
        batch.insert(ks_idem, idem_key(&cfg.name, ik), serde_json::to_vec(&entry)?);
    }
    batch.commit()?;
    index_job_queue(&job.job_id, &cfg.name);
    Ok((job, false))
}

/// Automatically reclaims expired leases whose workers crashed or timed out, expires overdue
/// `expires_at_ms` jobs, and performs atomic 1-hop `dead_letter_queue` routing in `db.batch()`.
pub fn reclaim_expired_leases(
    db: &Database,
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_name: &str,
    now_ms: i64,
) -> Result<usize, StorageError> {
    let cfg = get_queue(ks_queues, queue_name)?;
    let prefix = format!("{}\0", cfg.name);
    let mut reclaimed = 0usize;
    let now = now_rfc3339();

    let mut dlq_cfg_cache: Option<WorkQueueConfig> = None;
    let mut batch = db.batch();
    let mut has_writes = false;

    // Stream prefix and skip completed/dead/expired jobs BEFORE JSON deserialization!
    for guard in ks_jobs.prefix(&prefix) {
        let (_, v) = guard.into_inner()?;
        if let Ok(raw) = std::str::from_utf8(&v)
            && !raw.contains("\"leased\"")
            && !raw.contains("\"pending\"")
        {
            continue;
        }
        let Ok(mut job) = serde_json::from_slice::<WorkQueueJob>(&v) else {
            continue;
        };
        if job.status == "pending"
            && job.expires_at_ms.is_some_and(|exp| exp <= now_ms)
        {
            job.status = "expired".to_string();
            job.updated_at = now.clone();
            batch.insert(
                ks_jobs,
                job_key(&cfg.name, &job.job_id),
                serde_json::to_vec(&job)?,
            );
            has_writes = true;
            continue;
        }
        if job.status == "leased"
            && job.lease_expires_at_ms.is_some_and(|exp| exp <= now_ms)
        {
            job.leased_by = None;
            job.lease_token = None;
            job.leased_by_machine_id = None;
            job.lease_expires_at_ms = None;
            if job.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
                job.status = "expired".to_string();
                job.last_error = Some("job TTL expired while leased".to_string());
            } else if job.attempts >= job.max_attempts {
                job.status = "dead".to_string();
                job.last_error = Some(format!(
                    "lease expired after {}/{} attempts — moved to DLQ",
                    job.attempts, job.max_attempts
                ));
                if job.dead_lettered_from.is_none()
                    && let Some(ref dlq_name) = cfg.dead_letter_queue
                    && dlq_name != &cfg.name
                {
                    if dlq_cfg_cache.is_none() {
                        dlq_cfg_cache =
                            Some(ensure_queue(ks_queues, &cfg.origin_machine_id, dlq_name)?);
                    }
                    if let Some(ref dlq_cfg) = dlq_cfg_cache {
                        let dlq_job = build_dlq_job(&cfg, dlq_cfg, &job, now_ms, &now);
                        batch.insert(
                            ks_jobs,
                            job_key(&dlq_cfg.name, &dlq_job.job_id),
                            serde_json::to_vec(&dlq_job)?,
                        );
                    }
                }
            } else {
                let shift = job.attempts.saturating_sub(1).min(12);
                let delay = cfg
                    .backoff_base_ms
                    .saturating_mul(1u64 << shift)
                    .min(cfg.backoff_max_ms);
                job.status = "pending".to_string();
                job.run_at_ms = now_ms.saturating_add(delay as i64);
                job.last_error = Some(format!(
                    "lease expired (attempt {}/{}); requeued with {delay}ms backoff",
                    job.attempts, job.max_attempts
                ));
            }
            job.updated_at = now.clone();
            batch.insert(
                ks_jobs,
                job_key(&cfg.name, &job.job_id),
                serde_json::to_vec(&job)?,
            );
            has_writes = true;
            reclaimed += 1;
        }
    }
    if has_writes {
        batch.commit()?;
    }
    Ok(reclaimed)
}

/// Reclaims expired leases across ALL queues (called periodically by daemon maintenance).
pub fn reclaim_all_expired_leases(
    db: &Database,
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
) -> Result<usize, StorageError> {
    let now_ms = now_epoch_ms();
    let mut total = 0usize;
    for q in list_queues(ks_queues)? {
        total += reclaim_expired_leases(db, ks_queues, ks_jobs, &q.name, now_ms)?;
    }
    Ok(total)
}

/// Runs full queue hygiene across all queues: reclaims expired leases, marks TTL-expired jobs,
/// routes 1-hop DLQ jobs atomically, prunes expired completed/expired jobs and expired
/// idempotency entries, and triggers `major_compact()` when any keys were pruned.
pub fn maintain_work_queues(
    db: &Database,
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    ks_idem: &Keyspace,
) -> Result<QueueMaintenanceReport, StorageError> {
    let mut report = QueueMaintenanceReport::default();
    let now_ms = now_epoch_ms();
    let now_utc = UtcDateTime::now();
    let now_rfc = now_utc.to_rfc3339();
    let queues = list_queues(ks_queues)?;

    for cfg in queues {
        let prefix = format!("{}\0", cfg.name);
        let jobs = decode_ks_prefix::<WorkQueueJob>(ks_jobs, &prefix)?;
        let retention_secs = i64::try_from(cfg.completed_retention_ms / 1000).unwrap_or(86_400);
        let cutoff_utc = now_utc.checked_add_secs(-retention_secs);

        let mut dlq_cfg_cache: Option<WorkQueueConfig> = None;
        let mut batch = db.batch();
        let mut has_writes = false;

        for mut job in jobs {
            if job.status == "leased"
                && job.lease_expires_at_ms.is_some_and(|exp| exp <= now_ms)
            {
                job.leased_by = None;
                job.lease_token = None;
                job.leased_by_machine_id = None;
                job.lease_expires_at_ms = None;
                if job.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
                    job.status = "expired".to_string();
                    job.last_error = Some("job TTL expired while leased".to_string());
                    report.expired += 1;
                } else if job.attempts >= job.max_attempts {
                    job.status = "dead".to_string();
                    job.last_error = Some(format!(
                        "lease expired after {}/{} attempts — moved to DLQ",
                        job.attempts, job.max_attempts
                    ));
                    if job.dead_lettered_from.is_none()
                        && let Some(ref dlq_name) = cfg.dead_letter_queue
                        && dlq_name != &cfg.name
                    {
                        if dlq_cfg_cache.is_none() {
                            dlq_cfg_cache =
                                Some(ensure_queue(ks_queues, &cfg.origin_machine_id, dlq_name)?);
                        }
                        if let Some(ref dlq_cfg) = dlq_cfg_cache {
                            let dlq_job = build_dlq_job(&cfg, dlq_cfg, &job, now_ms, &now_rfc);
                            batch.insert(
                                ks_jobs,
                                job_key(&dlq_cfg.name, &dlq_job.job_id),
                                serde_json::to_vec(&dlq_job)?,
                            );
                            report.dlq_routed += 1;
                        }
                    }
                } else {
                    let shift = job.attempts.saturating_sub(1).min(12);
                    let delay = cfg
                        .backoff_base_ms
                        .saturating_mul(1u64 << shift)
                        .min(cfg.backoff_max_ms);
                    job.status = "pending".to_string();
                    job.run_at_ms = now_ms.saturating_add(delay as i64);
                    job.last_error = Some(format!(
                        "lease expired (attempt {}/{}); requeued with {delay}ms backoff",
                        job.attempts, job.max_attempts
                    ));
                }
                job.updated_at = now_rfc.clone();
                batch.insert(
                    ks_jobs,
                    job_key(&cfg.name, &job.job_id),
                    serde_json::to_vec(&job)?,
                );
                has_writes = true;
                report.reclaimed += 1;
            } else if job.status == "pending"
                && job.expires_at_ms.is_some_and(|exp| exp <= now_ms)
            {
                job.status = "expired".to_string();
                job.updated_at = now_rfc.clone();
                batch.insert(
                    ks_jobs,
                    job_key(&cfg.name, &job.job_id),
                    serde_json::to_vec(&job)?,
                );
                has_writes = true;
                report.expired += 1;
            } else if matches!(job.status.as_str(), "completed" | "expired")
                && let Some(cutoff) = cutoff_utc
            {
                let ref_ts = job.completed_at.as_deref().unwrap_or(&job.updated_at);
                if let Some(parsed_ts) = UtcDateTime::parse_rfc3339(ref_ts)
                    && parsed_ts <= cutoff
                {
                    batch.remove(ks_jobs, job_key(&cfg.name, &job.job_id));
                    has_writes = true;
                    report.pruned_completed += 1;
                }
            }
        }

        // Prune expired idempotency entries for this queue
        let mut expired_idem_keys: Vec<Vec<u8>> = Vec::new();
        for guard in ks_idem.prefix(&prefix) {
            let (k, v) = guard.into_inner()?;
            let should_prune = match decode_idempotency_entry(&v) {
                Some((_, Some(exp))) => exp <= now_ms,
                Some((jid, None)) => !ks_jobs.contains_key(job_key(&cfg.name, &jid))?,
                None => true,
            };
            if should_prune {
                expired_idem_keys.push(k.to_vec());
            }
        }
        for k in expired_idem_keys {
            batch.remove(ks_idem, k);
            has_writes = true;
            report.pruned_idem += 1;
        }

        if has_writes {
            batch.commit()?;
        }
    }

    if report.pruned_completed > 0 && ks_jobs.table_count() > 0 {
        let _ = ks_jobs.major_compact();
    }
    if report.pruned_idem > 0 && ks_idem.table_count() > 0 {
        let _ = ks_idem.major_compact();
    }

    Ok(report)
}

fn sort_jobs_by_priority(jobs: &mut [WorkQueueJob]) {
    jobs.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.run_at_ms.cmp(&b.run_at_ms))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.job_id.cmp(&b.job_id))
    });
}

fn select_jobs_for_pull(
    queue_name: &str,
    mut ready: Vec<WorkQueueJob>,
    requested_lanes: &[String],
    strategy: &str,
    cap: usize,
) -> Vec<WorkQueueJob> {
    if ready.is_empty() || cap == 0 {
        return Vec::new();
    }

    match strategy {
        "strict" => {
            let mut by_lane: BTreeMap<String, Vec<WorkQueueJob>> = BTreeMap::new();
            for job in ready {
                by_lane.entry(job.lane.clone()).or_default().push(job);
            }
            for list in by_lane.values_mut() {
                sort_jobs_by_priority(list);
            }
            let lane_order: Vec<String> = if !requested_lanes.is_empty() {
                requested_lanes.to_vec()
            } else {
                by_lane.keys().cloned().collect()
            };
            let mut selected = Vec::with_capacity(cap);
            for lane in lane_order {
                if selected.len() >= cap {
                    break;
                }
                if let Some(list) = by_lane.remove(&lane) {
                    let take_n = cap - selected.len();
                    selected.extend(list.into_iter().take(take_n));
                }
            }
            selected
        }
        "round_robin" => {
            let mut by_lane: BTreeMap<String, Vec<WorkQueueJob>> = BTreeMap::new();
            for job in ready {
                by_lane.entry(job.lane.clone()).or_default().push(job);
            }
            for list in by_lane.values_mut() {
                sort_jobs_by_priority(list);
            }
            let active_lanes: Vec<String> = if !requested_lanes.is_empty() {
                requested_lanes
                    .iter()
                    .filter(|l| by_lane.contains_key(l.as_str()))
                    .cloned()
                    .collect()
            } else {
                by_lane.keys().cloned().collect()
            };
            if active_lanes.is_empty() {
                return Vec::new();
            }

            let mut lane_queues: Vec<(String, VecDeque<WorkQueueJob>)> = active_lanes
                .iter()
                .filter_map(|l| by_lane.remove(l).map(|v| (l.clone(), VecDeque::from(v))))
                .collect();
            let n = lane_queues.len();
            if n == 0 {
                return Vec::new();
            }

            let cursors = LANE_RR_CURSORS.get_or_init(|| Mutex::new(HashMap::new()));
            let last_lane_opt = cursors.lock().unwrap().get(queue_name).cloned();

            let mut idx = match last_lane_opt.as_deref() {
                None => 0,
                Some(last_lane) => {
                    if let Some(pos) = lane_queues.iter().position(|(l, _)| l == last_lane) {
                        (pos + 1) % n
                    } else if !requested_lanes.is_empty() {
                        if let Some(last_req_pos) =
                            requested_lanes.iter().position(|l| l == last_lane)
                        {
                            lane_queues
                                .iter()
                                .position(|(l, _)| {
                                    requested_lanes
                                        .iter()
                                        .position(|r| r == l)
                                        .is_some_and(|p| p > last_req_pos)
                                })
                                .unwrap_or(0)
                        } else {
                            0
                        }
                    } else {
                        lane_queues
                            .iter()
                            .position(|(l, _)| l.as_str() > last_lane)
                            .unwrap_or(0)
                    }
                }
            };

            let mut selected = Vec::with_capacity(cap);
            let mut last_picked_lane: Option<String> = None;
            while selected.len() < cap {
                let mut picked_this_round = false;
                for _ in 0..n {
                    if let Some(job) = lane_queues[idx].1.pop_front() {
                        last_picked_lane = Some(lane_queues[idx].0.clone());
                        selected.push(job);
                        idx = (idx + 1) % n;
                        picked_this_round = true;
                        break;
                    }
                    idx = (idx + 1) % n;
                }
                if !picked_this_round {
                    break;
                }
            }

            if let Some(last) = last_picked_lane {
                let mut guard = cursors.lock().unwrap();
                if guard.len() > 4096 && !guard.contains_key(queue_name) {
                    guard.clear();
                }
                guard.insert(queue_name.to_string(), last);
            }
            selected
        }
        _ => {
            // Default: "priority"
            sort_jobs_by_priority(&mut ready);
            ready.into_iter().take(cap).collect()
        }
    }
}

/// Atomically leases up to `limit` ready jobs from `queue_name`, supporting optional lane
/// filtering, per-lane pause honoring, and `"priority"`, `"round_robin"`, or `"strict"` pull strategies.
#[allow(clippy::too_many_arguments)]
pub fn pull_jobs_with_options(
    db: &Database,
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_name: &str,
    limit: usize,
    worker_id: &str,
    worker_machine_id: &str,
    lease_ms: Option<u64>,
    options: Option<&WorkQueuePullOptions>,
) -> Result<Vec<WorkQueueJob>, StorageError> {
    let name = normalize_queue_name(queue_name)?;
    let strategy = normalize_pull_strategy(options.map(|o| o.strategy.as_str()))?;
    let mut requested_lanes: Vec<String> = Vec::new();
    let mut seen_req: HashSet<String> = HashSet::new();
    if let Some(opts) = options {
        for raw_lane in &opts.lanes {
            let trimmed = raw_lane.trim();
            if trimmed.is_empty() {
                continue;
            }
            let norm = normalize_lane_name(trimmed)?;
            if seen_req.insert(norm.clone()) {
                requested_lanes.push(norm);
            }
        }
    }

    let cfg = match get_queue(ks_queues, &name) {
        Ok(c) => c,
        Err(StorageError::NotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    if cfg.paused {
        return Ok(Vec::new());
    }
    let paused_set: HashSet<&str> = cfg.paused_lanes.iter().map(String::as_str).collect();
    if !requested_lanes.is_empty() {
        requested_lanes.retain(|l| !paused_set.contains(l.as_str()));
        if requested_lanes.is_empty() {
            return Ok(Vec::new());
        }
    }
    let allowed_req_set: HashSet<&str> = requested_lanes.iter().map(String::as_str).collect();

    let now_ms = now_epoch_ms();
    let now = now_rfc3339();
    let prefix = format!("{name}\0");

    let mut dlq_cfg_cache: Option<WorkQueueConfig> = None;
    let mut batch = db.batch();
    let mut has_writes = false;
    let mut ready: Vec<WorkQueueJob> = Vec::new();
    let mut reclaimed_ready: HashMap<String, WorkQueueJob> = HashMap::new();
    let mut indexed_dlq: Vec<(String, String)> = Vec::new();

    // Single-pass streaming scan: skip completed/dead/expired jobs BEFORE JSON deserialization!
    for guard in ks_jobs.prefix(&prefix) {
        let (_, v) = guard.into_inner()?;
        if let Ok(raw) = std::str::from_utf8(&v)
            && !raw.contains("\"pending\"")
            && !raw.contains("\"leased\"")
        {
            continue;
        }
        let Ok(mut job) = serde_json::from_slice::<WorkQueueJob>(&v) else {
            continue;
        };
        if job.status == "pending" && job.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
            job.status = "expired".to_string();
            job.updated_at = now.clone();
            batch.insert(
                ks_jobs,
                job_key(&name, &job.job_id),
                serde_json::to_vec(&job)?,
            );
            has_writes = true;
            continue;
        }
        if job.status == "leased" && job.lease_expires_at_ms.is_some_and(|exp| exp <= now_ms) {
            job.leased_by = None;
            job.lease_token = None;
            job.leased_by_machine_id = None;
            job.lease_expires_at_ms = None;
            if job.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
                job.status = "expired".to_string();
                job.last_error = Some("job TTL expired while leased".to_string());
            } else if job.attempts >= job.max_attempts {
                job.status = "dead".to_string();
                job.last_error = Some(format!(
                    "lease expired after {}/{} attempts — moved to DLQ",
                    job.attempts, job.max_attempts
                ));
                if job.dead_lettered_from.is_none()
                    && let Some(ref dlq_name) = cfg.dead_letter_queue
                    && dlq_name != &cfg.name
                {
                    if dlq_cfg_cache.is_none() {
                        dlq_cfg_cache =
                            Some(ensure_queue(ks_queues, &cfg.origin_machine_id, dlq_name)?);
                    }
                    if let Some(ref dlq_cfg) = dlq_cfg_cache {
                        let dlq_job = build_dlq_job(&cfg, dlq_cfg, &job, now_ms, &now);
                        batch.insert(
                            ks_jobs,
                            job_key(&dlq_cfg.name, &dlq_job.job_id),
                            serde_json::to_vec(&dlq_job)?,
                        );
                        indexed_dlq.push((dlq_job.job_id, dlq_cfg.name.clone()));
                    }
                }
            } else {
                let shift = job.attempts.saturating_sub(1).min(12);
                let delay = cfg
                    .backoff_base_ms
                    .saturating_mul(1u64 << shift)
                    .min(cfg.backoff_max_ms);
                job.status = "pending".to_string();
                job.run_at_ms = now_ms.saturating_add(delay as i64);
                job.last_error = Some(format!(
                    "lease expired (attempt {}/{}); requeued with {delay}ms backoff",
                    job.attempts, job.max_attempts
                ));
            }
            job.updated_at = now.clone();
            let immediately_ready = job.status == "pending"
                && job.run_at_ms <= now_ms
                && job.expires_at_ms.is_none_or(|exp| exp > now_ms)
                && !paused_set.contains(job.lane.as_str())
                && (allowed_req_set.is_empty() || allowed_req_set.contains(job.lane.as_str()));
            if immediately_ready {
                reclaimed_ready.insert(job.job_id.clone(), job.clone());
                ready.push(job);
            } else {
                batch.insert(
                    ks_jobs,
                    job_key(&name, &job.job_id),
                    serde_json::to_vec(&job)?,
                );
                has_writes = true;
            }
            continue;
        }
        if job.status == "pending"
            && job.run_at_ms <= now_ms
            && job.expires_at_ms.is_none_or(|exp| exp > now_ms)
            && !paused_set.contains(job.lane.as_str())
            && (allowed_req_set.is_empty() || allowed_req_set.contains(job.lane.as_str()))
        {
            ready.push(job);
        }
    }

    let cap = limit.clamp(1, 100);
    let selected = select_jobs_for_pull(&name, ready, &requested_lanes, &strategy, cap);

    let eff_lease_ms = lease_ms
        .unwrap_or(cfg.default_visibility_timeout_ms)
        .clamp(1_000, 3_600_000);
    let expires_at = now_ms.saturating_add(eff_lease_ms as i64);

    let mut leased = Vec::with_capacity(selected.len());
    for mut job in selected {
        reclaimed_ready.remove(&job.job_id);
        job.status = "leased".to_string();
        job.attempts = job.attempts.saturating_add(1);
        job.leased_by = Some(worker_id.to_string());
        job.lease_token = Some(generate_lease_token()?);
        job.leased_by_machine_id = Some(worker_machine_id.to_string());
        job.lease_expires_at_ms = Some(expires_at);
        job.updated_at = now.clone();
        batch.insert(ks_jobs, job_key(&name, &job.job_id), serde_json::to_vec(&job)?);
        has_writes = true;
        leased.push(job);
    }
    for (_, rem_job) in reclaimed_ready {
        batch.insert(
            ks_jobs,
            job_key(&name, &rem_job.job_id),
            serde_json::to_vec(&rem_job)?,
        );
        has_writes = true;
    }
    if has_writes {
        batch.commit()?;
    }
    for (jid, q) in indexed_dlq {
        index_job_queue(&jid, &q);
    }
    for job in &leased {
        index_job_queue(&job.job_id, &name);
    }
    Ok(leased)
}

/// Atomically leases up to `limit` ready jobs from `queue_name`, ordered by:
/// `(priority DESC, run_at_ms ASC, created_at ASC)` across all non-paused lanes.
#[allow(clippy::too_many_arguments)]
pub fn pull_jobs(
    db: &Database,
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_name: &str,
    limit: usize,
    worker_id: &str,
    worker_machine_id: &str,
    lease_ms: Option<u64>,
) -> Result<Vec<WorkQueueJob>, StorageError> {
    pull_jobs_with_options(
        db,
        ks_queues,
        ks_jobs,
        queue_name,
        limit,
        worker_id,
        worker_machine_id,
        lease_ms,
        None,
    )
}

fn find_job_raw(
    ks_jobs: &Keyspace,
    queue_hint: Option<&str>,
    job_id: &str,
) -> Result<WorkQueueJob, StorageError> {
    if let Some(raw_q) = queue_hint.map(str::trim).filter(|s| !s.is_empty()) {
        let q = normalize_queue_name(raw_q)?;
        if let Some(bytes) = ks_jobs.get(job_key(&q, job_id))? {
            index_job_queue(job_id, &q);
            return Ok(serde_json::from_slice(&bytes)?);
        }
        return Err(StorageError::NotFound(format!(
            "queue job '{job_id}' not found in queue '{q}'"
        )));
    }
    if let Some(cached_q) = lookup_indexed_job_queue(job_id)
        && let Some(bytes) = ks_jobs.get(job_key(&cached_q, job_id))?
    {
        return Ok(serde_json::from_slice(&bytes)?);
    }
    for job in decode_ks_all::<WorkQueueJob>(ks_jobs)? {
        if job.job_id == job_id {
            index_job_queue(&job.job_id, &job.queue);
            return Ok(job);
        }
    }
    Err(StorageError::NotFound(format!("queue job '{job_id}' not found")))
}

/// Looks up a job for public inspection. Never leaks `leased_by` or `lease_token`,
/// and when a non-empty `queue_hint` is supplied, strictly scopes lookup to that queue.
pub fn find_job(
    ks_jobs: &Keyspace,
    queue_hint: Option<&str>,
    job_id: &str,
) -> Result<WorkQueueJob, StorageError> {
    find_job_raw(ks_jobs, queue_hint, job_id).map(WorkQueueJob::redacted_for_inspection)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn verify_lease_credentials(
    job: &WorkQueueJob,
    job_id: &str,
    worker_id: Option<&str>,
    lease_token: Option<&str>,
) -> Result<(), StorageError> {
    let caller = worker_id.map(str::trim).filter(|s| !s.is_empty());
    let owner_ok = match (job.leased_by.as_deref(), caller) {
        (Some(expected), Some(actual)) => ct_eq(expected.as_bytes(), actual.as_bytes()),
        _ => false,
    };
    if !owner_ok {
        return Err(StorageError::InvalidInput(format!(
            "job '{job_id}' lease is held by a different worker"
        )));
    }
    if let Some(raw_tok) = lease_token {
        let tok = raw_tok.trim();
        let token_ok = match job.lease_token.as_deref() {
            Some(expected) if !tok.is_empty() => ct_eq(expected.as_bytes(), tok.as_bytes()),
            _ => false,
        };
        if !token_ok {
            return Err(StorageError::InvalidInput(format!(
                "invalid lease_token for job '{job_id}'"
            )));
        }
    }
    Ok(())
}

pub fn heartbeat_job(
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_hint: Option<&str>,
    job_id: &str,
    worker_id: Option<&str>,
    extend_ms: Option<u64>,
) -> Result<WorkQueueJob, StorageError> {
    heartbeat_job_with_token(
        ks_queues,
        ks_jobs,
        queue_hint,
        job_id,
        worker_id,
        None,
        extend_ms,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn heartbeat_job_with_token(
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_hint: Option<&str>,
    job_id: &str,
    worker_id: Option<&str>,
    lease_token: Option<&str>,
    extend_ms: Option<u64>,
) -> Result<WorkQueueJob, StorageError> {
    let mut job = find_job_raw(ks_jobs, queue_hint, job_id)?;
    if job.status != "leased" {
        return Err(StorageError::InvalidInput(format!(
            "cannot heartbeat job '{job_id}' in status '{}'",
            job.status
        )));
    }
    verify_lease_credentials(&job, job_id, worker_id, lease_token)?;
    let now_ms = now_epoch_ms();
    if job.lease_expires_at_ms.is_some_and(|exp| exp <= now_ms) {
        return Err(StorageError::InvalidInput(format!(
            "cannot heartbeat job '{job_id}': lease has already expired"
        )));
    }
    let cfg = get_queue(ks_queues, &job.queue)?;
    let ext = extend_ms
        .unwrap_or(cfg.default_visibility_timeout_ms)
        .clamp(1_000, 3_600_000);
    job.lease_expires_at_ms = Some(now_ms.saturating_add(ext as i64));
    job.updated_at = now_rfc3339();
    ks_jobs.insert(job_key(&job.queue, &job.job_id), serde_json::to_vec(&job)?)?;
    Ok(job)
}

pub fn ack_job(
    ks_jobs: &Keyspace,
    queue_hint: Option<&str>,
    job_id: &str,
    worker_id: Option<&str>,
    result: Option<Value>,
) -> Result<WorkQueueJob, StorageError> {
    ack_job_with_token(ks_jobs, queue_hint, job_id, worker_id, None, result)
}

pub fn ack_job_with_token(
    ks_jobs: &Keyspace,
    queue_hint: Option<&str>,
    job_id: &str,
    worker_id: Option<&str>,
    lease_token: Option<&str>,
    result: Option<Value>,
) -> Result<WorkQueueJob, StorageError> {
    let mut job = find_job_raw(ks_jobs, queue_hint, job_id)?;
    if job.status != "leased" {
        return Err(StorageError::InvalidInput(format!(
            "cannot ack job '{job_id}' in status '{}' (must be 'leased')",
            job.status
        )));
    }
    verify_lease_credentials(&job, job_id, worker_id, lease_token)?;
    if job.lease_expires_at_ms.is_some_and(|exp| exp <= now_epoch_ms()) {
        return Err(StorageError::InvalidInput(format!(
            "cannot ack job '{job_id}': lease has already expired"
        )));
    }
    let clean_result = result.filter(|v| !v.is_null());
    if let Some(ref rv) = clean_result
        && serde_json::to_vec(rv)?.len() > MAX_WORK_QUEUE_PAYLOAD_BYTES
    {
        return Err(StorageError::InvalidInput(format!(
            "queue ack result exceeds maximum size of {} bytes",
            MAX_WORK_QUEUE_PAYLOAD_BYTES
        )));
    }
    let now = now_rfc3339();
    job.status = "completed".to_string();
    job.leased_by = None;
    job.lease_token = None;
    job.leased_by_machine_id = None;
    job.lease_expires_at_ms = None;
    job.result = clean_result;
    job.completed_at = Some(now.clone());
    job.updated_at = now;
    ks_jobs.insert(job_key(&job.queue, &job.job_id), serde_json::to_vec(&job)?)?;
    Ok(job)
}

/// Nacks a job with exponential backoff retry; automatically moves to Dead-Letter Queue (`status = "dead"`)
/// and performs atomic 1-hop `dead_letter_queue` routing in `db.batch()` when `force_dead == true`
/// or `attempts >= max_attempts`. Marks overdue jobs `"expired"` when `expires_at_ms <= now`.
#[allow(clippy::too_many_arguments)]
pub fn nack_job(
    db: &Database,
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_hint: Option<&str>,
    job_id: &str,
    worker_id: Option<&str>,
    error: Option<&str>,
    retry_delay_ms: Option<u64>,
    force_dead: bool,
) -> Result<WorkQueueJob, StorageError> {
    nack_job_with_token(
        db,
        ks_queues,
        ks_jobs,
        queue_hint,
        job_id,
        worker_id,
        None,
        error,
        retry_delay_ms,
        force_dead,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn nack_job_with_token(
    db: &Database,
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_hint: Option<&str>,
    job_id: &str,
    worker_id: Option<&str>,
    lease_token: Option<&str>,
    error: Option<&str>,
    retry_delay_ms: Option<u64>,
    force_dead: bool,
) -> Result<WorkQueueJob, StorageError> {
    let mut job = find_job_raw(ks_jobs, queue_hint, job_id)?;
    if job.status != "leased" {
        return Err(StorageError::InvalidInput(format!(
            "cannot nack job '{job_id}' in status '{}' (must be 'leased')",
            job.status
        )));
    }
    verify_lease_credentials(&job, job_id, worker_id, lease_token)?;
    let now_ms = now_epoch_ms();
    if job.lease_expires_at_ms.is_some_and(|exp| exp <= now_ms) {
        return Err(StorageError::InvalidInput(format!(
            "cannot nack job '{job_id}': lease has already expired"
        )));
    }
    let cfg = get_queue(ks_queues, &job.queue)?;
    let now = now_rfc3339();
    job.leased_by = None;
    job.lease_token = None;
    job.leased_by_machine_id = None;
    job.lease_expires_at_ms = None;
    job.last_error = error
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(16_384).collect::<String>())
        .or(job.last_error);

    let mut batch = db.batch();
    if force_dead || job.attempts >= job.max_attempts {
        job.status = "dead".to_string();
        if job.dead_lettered_from.is_none()
            && let Some(ref dlq_name) = cfg.dead_letter_queue
            && dlq_name != &cfg.name
        {
            let dlq_cfg = ensure_queue(ks_queues, &cfg.origin_machine_id, dlq_name)?;
            let dlq_job = build_dlq_job(&cfg, &dlq_cfg, &job, now_ms, &now);
            batch.insert(
                ks_jobs,
                job_key(&dlq_cfg.name, &dlq_job.job_id),
                serde_json::to_vec(&dlq_job)?,
            );
        }
    } else if job.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
        job.status = "expired".to_string();
    } else {
        const MAX_RETRY_DELAY_MS: u64 = 30 * 86_400_000;
        let delay = retry_delay_ms
            .unwrap_or_else(|| {
                let shift = job.attempts.saturating_sub(1).min(12);
                cfg.backoff_base_ms
                    .saturating_mul(1u64 << shift)
                    .min(cfg.backoff_max_ms)
            })
            .min(MAX_RETRY_DELAY_MS);
        job.status = "pending".to_string();
        job.run_at_ms = now_ms.saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
    }
    job.updated_at = now;
    batch.insert(
        ks_jobs,
        job_key(&job.queue, &job.job_id),
        serde_json::to_vec(&job)?,
    );
    batch.commit()?;
    Ok(job)
}

pub fn list_jobs_in_lane(
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_name: &str,
    status_filter: Option<&str>,
    lane_filter: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<(Vec<WorkQueueJob>, usize), StorageError> {
    let name = normalize_queue_name(queue_name)?;
    let _ = get_queue(ks_queues, &name)?;
    let norm_lane = match lane_filter.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(normalize_lane_name(raw)?),
        None => None,
    };
    let now_ms = now_epoch_ms();
    let prefix = format!("{name}\0");
    let mut rows = decode_ks_prefix::<WorkQueueJob>(ks_jobs, &prefix)?;
    if let Some(ref lane) = norm_lane {
        rows.retain(|j| j.lane == *lane);
    }
    if let Some(sf) = status_filter
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
    {
        match sf.to_ascii_lowercase().as_str() {
            "delayed" => rows.retain(|j| j.status == "pending" && j.run_at_ms > now_ms),
            "ready" => rows.retain(|j| j.status == "pending" && j.run_at_ms <= now_ms),
            "dlq" | "dead" => rows.retain(|j| j.status == "dead"),
            other => rows.retain(|j| j.status.eq_ignore_ascii_case(other)),
        }
    }
    rows.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    let total = rows.len();
    let cap = limit.clamp(1, 5000);
    let page = rows
        .into_iter()
        .skip(offset)
        .take(cap)
        .map(WorkQueueJob::redacted_for_inspection)
        .collect();
    Ok((page, total))
}

pub fn list_jobs(
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_name: &str,
    status_filter: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<(Vec<WorkQueueJob>, usize), StorageError> {
    list_jobs_in_lane(
        ks_queues,
        ks_jobs,
        queue_name,
        status_filter,
        None,
        offset,
        limit,
    )
}

/// Replays one dead-letter job (by `job_id`) or ALL dead-letter jobs in `queue_name`.
pub fn replay_dlq(
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_name: &str,
    job_id_opt: Option<&str>,
) -> Result<usize, StorageError> {
    let name = normalize_queue_name(queue_name)?;
    let cfg = get_queue(ks_queues, &name)?;
    let now_ms = now_epoch_ms();
    let now = now_rfc3339();
    let prefix = format!("{name}\0");
    let jobs = decode_ks_prefix::<WorkQueueJob>(ks_jobs, &prefix)?;
    let mut replayed = 0usize;
    for mut job in jobs {
        if job.status != "dead" {
            continue;
        }
        if let Some(target_id) = job_id_opt
            && job.job_id != target_id
        {
            continue;
        }
        job.status = "pending".to_string();
        job.attempts = 0;
        job.run_at_ms = now_ms;
        job.leased_by = None;
        job.lease_token = None;
        job.leased_by_machine_id = None;
        job.lease_expires_at_ms = None;
        if job.expires_at_ms.is_some_and(|exp| exp <= now_ms) {
            job.expires_at_ms = cfg
                .default_ttl_ms
                .map(|ttl| now_ms.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX)));
        }
        job.last_error = None;
        job.updated_at = now.clone();
        ks_jobs.insert(job_key(&name, &job.job_id), serde_json::to_vec(&job)?)?;
        replayed += 1;
    }
    Ok(replayed)
}

pub fn queue_stats(
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
    queue_name: &str,
) -> Result<WorkQueueStats, StorageError> {
    let cfg = get_queue(ks_queues, queue_name)?;
    let now_ms = now_epoch_ms();
    let prefix = format!("{}\0", cfg.name);
    let jobs = decode_ks_prefix::<WorkQueueJob>(ks_jobs, &prefix)?;
    let paused_set: HashSet<&str> = cfg.paused_lanes.iter().map(String::as_str).collect();
    let mut ready = 0usize;
    let mut delayed = 0usize;
    let mut leased = 0usize;
    let mut completed = 0usize;
    let mut dead = 0usize;
    let mut expired = 0usize;
    let mut lanes: BTreeMap<String, LaneStats> = BTreeMap::new();

    for pl in &cfg.paused_lanes {
        lanes.entry(pl.clone()).or_insert_with(|| LaneStats {
            paused: true,
            ..Default::default()
        });
    }

    for j in &jobs {
        let lane_paused = cfg.paused || paused_set.contains(j.lane.as_str());
        let entry = lanes.entry(j.lane.clone()).or_insert_with(|| LaneStats {
            paused: lane_paused,
            ..Default::default()
        });
        entry.paused = lane_paused;
        match j.status.as_str() {
            "pending" if j.run_at_ms > now_ms => {
                delayed += 1;
                entry.delayed += 1;
            }
            "pending" => {
                ready += 1;
                entry.ready += 1;
            }
            "leased" => {
                leased += 1;
                entry.leased += 1;
            }
            "completed" => {
                completed += 1;
                entry.completed += 1;
            }
            "dead" => {
                dead += 1;
                entry.dead += 1;
            }
            "expired" => {
                expired += 1;
                entry.expired += 1;
            }
            _ => {}
        }
    }
    Ok(WorkQueueStats {
        queue: cfg.name,
        origin_machine_id: cfg.origin_machine_id,
        paused: cfg.paused,
        ready,
        delayed,
        leased,
        completed,
        dead,
        expired,
        max_depth: cfg.max_depth,
        total: jobs.len(),
        lanes,
    })
}

impl crate::Storage {
    pub fn pull_work_queue_jobs_with_options(
        &mut self,
        queue: &str,
        limit: usize,
        worker_id: &str,
        worker_machine_id: Option<&str>,
        lease_ms: Option<u64>,
        options: Option<&WorkQueuePullOptions>,
    ) -> Result<Vec<WorkQueueJob>, StorageError> {
        let mid = worker_machine_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| self.local_machine_id());
        pull_jobs_with_options(
            &self.db,
            &self.work_queues,
            &self.work_queue_jobs,
            queue,
            limit,
            worker_id,
            &mid,
            lease_ms,
            options,
        )
    }

    pub fn set_work_queue_lane_paused(
        &mut self,
        name: &str,
        lane: &str,
        paused: bool,
    ) -> Result<WorkQueueConfig, StorageError> {
        set_queue_lane_paused(&self.work_queues, name, lane, paused)
    }

    pub fn pause_work_queue_lane(
        &mut self,
        name: &str,
        lane: &str,
    ) -> Result<WorkQueueConfig, StorageError> {
        pause_queue_lane(&self.work_queues, name, lane)
    }

    pub fn resume_work_queue_lane(
        &mut self,
        name: &str,
        lane: &str,
    ) -> Result<WorkQueueConfig, StorageError> {
        resume_queue_lane(&self.work_queues, name, lane)
    }

    pub fn list_work_queue_jobs_in_lane(
        &self,
        queue: &str,
        status_filter: Option<&str>,
        lane_filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<WorkQueueJob>, usize), StorageError> {
        list_jobs_in_lane(
            &self.work_queues,
            &self.work_queue_jobs,
            queue,
            status_filter,
            lane_filter,
            offset,
            limit,
        )
    }
}

pub fn all_queues_stats(
    ks_queues: &Keyspace,
    ks_jobs: &Keyspace,
) -> Result<Vec<WorkQueueStats>, StorageError> {
    let queues = list_queues(ks_queues)?;
    let mut out = Vec::with_capacity(queues.len());
    for q in queues {
        if let Ok(st) = queue_stats(ks_queues, ks_jobs, &q.name) {
            out.push(st);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fjall::KeyspaceCreateOptions;

    #[test]
    fn expired_lease_is_rejected_by_heartbeat_ack_and_nack() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::builder(tmp.path()).open().unwrap();
        let ks_queues = db
            .keyspace("work_queues", KeyspaceCreateOptions::default)
            .unwrap();
        let ks_jobs = db
            .keyspace("work_queue_jobs", KeyspaceCreateOptions::default)
            .unwrap();
        let ks_idem = db
            .keyspace("work_queue_idempotency", KeyspaceCreateOptions::default)
            .unwrap();

        let (job, _) = push_job(
            &db,
            &ks_queues,
            &ks_jobs,
            &ks_idem,
            "m1",
            &WorkQueuePushInput {
                queue: "lease-test".into(),
                payload: json!({ "k": "v" }),
                ..Default::default()
            },
        )
        .unwrap();

        let pulled = pull_jobs(
            &db,
            &ks_queues,
            &ks_jobs,
            "lease-test",
            1,
            "worker-a",
            "m1",
            Some(5_000),
        )
        .unwrap();
        assert_eq!(pulled.len(), 1);
        assert_eq!(pulled[0].job_id, job.job_id);

        // Active lease succeeds on heartbeat
        let renewed = heartbeat_job(
            &ks_queues,
            &ks_jobs,
            Some("lease-test"),
            &job.job_id,
            Some("worker-a"),
            Some(5_000),
        )
        .unwrap();
        assert!(renewed.lease_expires_at_ms.unwrap() > now_epoch_ms());

        // Force lease expiration in storage to simulate clock passing lease_expires_at_ms
        let mut expired_job = renewed;
        expired_job.lease_expires_at_ms = Some(now_epoch_ms() - 1);
        ks_jobs
            .insert(
                job_key("lease-test", &expired_job.job_id),
                serde_json::to_vec(&expired_job).unwrap(),
            )
            .unwrap();

        let hb_err = heartbeat_job(
            &ks_queues,
            &ks_jobs,
            Some("lease-test"),
            &job.job_id,
            Some("worker-a"),
            Some(5_000),
        )
        .unwrap_err()
        .to_string();
        assert!(
            hb_err.contains("expired"),
            "expected expired lease error on heartbeat, got: {hb_err}"
        );

        let ack_err = ack_job(
            &ks_jobs,
            Some("lease-test"),
            &job.job_id,
            Some("worker-a"),
            Some(json!({ "ok": true })),
        )
        .unwrap_err()
        .to_string();
        assert!(
            ack_err.contains("expired"),
            "expected expired lease error on ack, got: {ack_err}"
        );

        let nack_err = nack_job(
            &db,
            &ks_queues,
            &ks_jobs,
            Some("lease-test"),
            &job.job_id,
            Some("worker-a"),
            Some("boom"),
            Some(0),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(
            nack_err.contains("expired"),
            "expected expired lease error on nack, got: {nack_err}"
        );
    }

    #[test]
    fn multi_lane_strict_round_robin_pause_resume_and_stats() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::builder(tmp.path()).open().unwrap();
        let ks_queues = db
            .keyspace("work_queues", KeyspaceCreateOptions::default)
            .unwrap();
        let ks_jobs = db
            .keyspace("work_queue_jobs", KeyspaceCreateOptions::default)
            .unwrap();
        let ks_idem = db
            .keyspace("work_queue_idempotency", KeyspaceCreateOptions::default)
            .unwrap();

        // Validate lane name constraints
        assert_eq!(normalize_lane_name("gpu:high-1.0_a").unwrap(), "gpu:high-1.0_a");
        assert!(normalize_lane_name("").is_err());
        assert!(normalize_lane_name(&"a".repeat(49)).is_err());
        assert!(normalize_lane_name("bad lane!").is_err());

        // 1. Strict strategy drains lanes strictly in listed order (even if batch has higher numeric priority!)
        let q_strict = "ml-strict-q";
        push_job(
            &db,
            &ks_queues,
            &ks_jobs,
            &ks_idem,
            "m1",
            &WorkQueuePushInput {
                queue: q_strict.into(),
                lane: Some("batch".into()),
                priority: Some(90),
                payload: json!({ "k": "b1" }),
                ..Default::default()
            },
        )
        .unwrap();
        push_job(
            &db,
            &ks_queues,
            &ks_jobs,
            &ks_idem,
            "m1",
            &WorkQueuePushInput {
                queue: q_strict.into(),
                lane: None, // defaults transparently to "default"
                priority: Some(10),
                payload: json!({ "k": "d1" }),
                ..Default::default()
            },
        )
        .unwrap();
        push_job(
            &db,
            &ks_queues,
            &ks_jobs,
            &ks_idem,
            "m1",
            &WorkQueuePushInput {
                queue: q_strict.into(),
                lane: Some("urgent".into()),
                priority: Some(1),
                payload: json!({ "k": "u1" }),
                ..Default::default()
            },
        )
        .unwrap();
        push_job(
            &db,
            &ks_queues,
            &ks_jobs,
            &ks_idem,
            "m1",
            &WorkQueuePushInput {
                queue: q_strict.into(),
                lane: Some("urgent".into()),
                priority: Some(5),
                payload: json!({ "k": "u2" }),
                ..Default::default()
            },
        )
        .unwrap();

        // Check per-lane stats before pulling
        let st_before = queue_stats(&ks_queues, &ks_jobs, q_strict).unwrap();
        assert_eq!(st_before.ready, 4);
        assert_eq!(st_before.lanes["urgent"].ready, 2);
        assert_eq!(st_before.lanes["default"].ready, 1);
        assert_eq!(st_before.lanes["batch"].ready, 1);
        assert!(!st_before.lanes["batch"].paused);

        let strict_opts = WorkQueuePullOptions {
            lanes: vec!["urgent".into(), "default".into(), "batch".into()],
            strategy: "strict".into(),
        };
        let pulled = pull_jobs_with_options(
            &db,
            &ks_queues,
            &ks_jobs,
            q_strict,
            4,
            "w1",
            "m1",
            Some(30_000),
            Some(&strict_opts),
        )
        .unwrap();
        let pulled_keys: Vec<&str> = pulled
            .iter()
            .map(|j| j.payload["k"].as_str().unwrap())
            .collect();
        // urgent(prio 5), urgent(prio 1), default, batch
        assert_eq!(pulled_keys, vec!["u2", "u1", "d1", "b1"]);
        let st_after = queue_stats(&ks_queues, &ks_jobs, q_strict).unwrap();
        assert_eq!(st_after.lanes["urgent"].leased, 2);
        assert_eq!(st_after.lanes["default"].leased, 1);
        assert_eq!(st_after.lanes["batch"].leased, 1);

        // 2. Round-robin fairness: huge high-priority batch backlog NEVER starves urgent/default!
        let q_rr = "ml-rr-q";
        for i in 0..10 {
            push_job(
                &db,
                &ks_queues,
                &ks_jobs,
                &ks_idem,
                "m1",
                &WorkQueuePushInput {
                    queue: q_rr.into(),
                    lane: Some("batch".into()),
                    priority: Some(100),
                    payload: json!({ "n": i }),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        for i in 0..3 {
            push_job(
                &db,
                &ks_queues,
                &ks_jobs,
                &ks_idem,
                "m1",
                &WorkQueuePushInput {
                    queue: q_rr.into(),
                    lane: Some("urgent".into()),
                    priority: Some(0),
                    payload: json!({ "n": i }),
                    ..Default::default()
                },
            )
            .unwrap();
            push_job(
                &db,
                &ks_queues,
                &ks_jobs,
                &ks_idem,
                "m1",
                &WorkQueuePushInput {
                    queue: q_rr.into(),
                    lane: None,
                    priority: Some(0),
                    payload: json!({ "n": i }),
                    ..Default::default()
                },
            )
            .unwrap();
        }

        let rr_opts = WorkQueuePullOptions {
            lanes: vec!["urgent".into(), "default".into(), "batch".into()],
            strategy: "round_robin".into(),
        };
        let mut rr_lanes = Vec::new();
        for _ in 0..6 {
            let one = pull_jobs_with_options(
                &db,
                &ks_queues,
                &ks_jobs,
                q_rr,
                1,
                "w-rr",
                "m1",
                Some(30_000),
                Some(&rr_opts),
            )
            .unwrap();
            assert_eq!(one.len(), 1);
            rr_lanes.push(one[0].lane.clone());
        }
        assert_eq!(
            rr_lanes,
            vec!["urgent", "default", "batch", "urgent", "default", "batch"]
        );

        // 3. Per-lane pause/resume: pause `batch`, ensure `urgent` still pulls while `batch` does not!
        let q_pause = "ml-pause-q";
        push_job(
            &db,
            &ks_queues,
            &ks_jobs,
            &ks_idem,
            "m1",
            &WorkQueuePushInput {
                queue: q_pause.into(),
                lane: Some("batch".into()),
                priority: Some(100),
                payload: json!({ "kind": "batch" }),
                ..Default::default()
            },
        )
        .unwrap();
        push_job(
            &db,
            &ks_queues,
            &ks_jobs,
            &ks_idem,
            "m1",
            &WorkQueuePushInput {
                queue: q_pause.into(),
                lane: Some("urgent".into()),
                priority: Some(1),
                payload: json!({ "kind": "urgent" }),
                ..Default::default()
            },
        )
        .unwrap();

        let cfg_paused = pause_queue_lane(&ks_queues, q_pause, "batch").unwrap();
        assert_eq!(cfg_paused.paused_lanes, vec!["batch".to_string()]);
        assert!(!cfg_paused.paused);

        let st_paused = queue_stats(&ks_queues, &ks_jobs, q_pause).unwrap();
        assert!(st_paused.lanes["batch"].paused);
        assert!(!st_paused.lanes["urgent"].paused);

        // Pulling across all lanes skips paused `batch` and leases `urgent`!
        let pulled_p = pull_jobs(&db, &ks_queues, &ks_jobs, q_pause, 5, "w-p", "m1", None).unwrap();
        assert_eq!(pulled_p.len(), 1);
        assert_eq!(pulled_p[0].lane, "urgent");

        // Next pull returns nothing while `batch` is paused
        let pulled_empty =
            pull_jobs(&db, &ks_queues, &ks_jobs, q_pause, 5, "w-p", "m1", None).unwrap();
        assert!(pulled_empty.is_empty());

        // Resume `batch` -> now `batch` pulls!
        let cfg_resumed = resume_queue_lane(&ks_queues, q_pause, "batch").unwrap();
        assert!(cfg_resumed.paused_lanes.is_empty());
        let pulled_after_resume =
            pull_jobs(&db, &ks_queues, &ks_jobs, q_pause, 5, "w-p", "m1", None).unwrap();
        assert_eq!(pulled_after_resume.len(), 1);
        assert_eq!(pulled_after_resume[0].lane, "batch");

        // 4. Lane-filtered job listing
        let (batch_jobs, batch_total) =
            list_jobs_in_lane(&ks_queues, &ks_jobs, q_pause, None, Some("batch"), 0, 10).unwrap();
        assert_eq!(batch_total, 1);
        assert_eq!(batch_jobs[0].lane, "batch");
    }
}
