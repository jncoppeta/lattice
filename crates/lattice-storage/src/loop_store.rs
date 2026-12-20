use std::collections::{BTreeMap, HashMap};

use fjall::Keyspace;
use lattice_core::utc::UtcDateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::adapter_store::{normalize_adapter_name, validate_http_header_name};
use crate::queue_store::{canonical_seat_slug, normalize_queue_name, now_epoch_ms};
use crate::schedule::ParsedCron;
use crate::transform::{
    FilterExpr, RouteMatchMode, RouteRule, TransformSpec, validate_dot_path, validate_filter_expr,
    validate_route_rules, validate_target_queue_ref, validate_transform_spec,
};
use crate::vault_store::normalize_secret_name;
use crate::{StorageError, decode_ks_all, decode_ks_prefix, seat_id_matches};

pub const NATIVE_LOOP_KINDS: &[&str] = &[
    "queue_consumer",
    "adapter_poll",
    "file_watch",
    "agent_watch",
];
pub const WEBHOOK_AUTH_MODES: &[&str] = &["hmac_sha256", "bearer", "header", "none"];
pub const WEBHOOK_AUTH_FORMATS: &[&str] = &["github", "stripe", "hex", "base64"];

pub const MAX_LOOP_RUN_LOGS_PER_LOOP: usize = 200;
pub const MAX_LOOP_RUN_LOGS_GLOBAL: usize = 20_000;
pub const LOOP_RUN_LOG_TTL_MS: i64 = 7 * 86_400_000;
pub const MAX_CURSOR_CHECKPOINT_BYTES: usize = 32 * 1024;
pub const MAX_FLOW_MANIFEST_BYTES: usize = 256 * 1024;
pub const MAX_WEBHOOK_BODY_BYTES_CAP: usize = 4 * 1024 * 1024;

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

fn default_true() -> bool {
    true
}

fn default_namespace() -> String {
    "host".to_string()
}

fn default_one_u32() -> u32 {
    1
}

fn default_backoff_base_ms() -> u64 {
    1_000
}

fn default_backoff_max_ms() -> u64 {
    300_000
}

fn default_circuit_breaker_threshold() -> u32 {
    5
}

fn default_webhook_auth_mode() -> String {
    "hmac_sha256".to_string()
}

fn default_webhook_auth_format() -> String {
    "github".to_string()
}

fn default_max_skew_secs() -> u64 {
    300
}

fn default_replay_ttl_secs() -> u64 {
    86_400
}

fn default_max_body_bytes() -> usize {
    1024 * 1024
}

fn default_version_one() -> u64 {
    1
}

fn opt_clean(v: Option<&str>) -> Option<String> {
    v.map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

fn has_ctl(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

pub fn normalize_loop_name(raw: &str) -> Result<String, StorageError> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err(StorageError::InvalidInput(
            "loop name cannot be empty".into(),
        ));
    }
    if s.len() > 96 {
        return Err(StorageError::InvalidInput(
            "loop name cannot exceed 96 characters".into(),
        ));
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid loop name '{raw}': allowed characters are a-z, 0-9, '-', '_', '.', ':'"
        )));
    }
    Ok(s)
}

pub fn normalize_flow_name(raw: &str) -> Result<String, StorageError> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err(StorageError::InvalidInput(
            "flow name cannot be empty".into(),
        ));
    }
    if s.len() > 96 {
        return Err(StorageError::InvalidInput(
            "flow name cannot exceed 96 characters".into(),
        ));
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid flow name '{raw}': allowed characters are a-z, 0-9, '-', '_', '.', ':'"
        )));
    }
    Ok(s)
}

/// Validates and normalizes a webhook slug (`^[a-z0-9][a-z0-9_-]{0,63}$`).
pub fn normalize_webhook_slug(raw: &str) -> Result<String, StorageError> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 64 {
        return Err(StorageError::InvalidInput(
            "webhook slug must be 1..=64 characters matching [a-z0-9][a-z0-9_-]{0,63}".into(),
        ));
    }
    let mut chars = s.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'));
    if !first_ok || !rest_ok {
        return Err(StorageError::InvalidInput(format!(
            "invalid webhook slug '{raw}': must match [a-z0-9][a-z0-9_-]{{0,63}}"
        )));
    }
    Ok(s)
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
            "invalid namespace '{raw}'"
        )));
    }
    Ok(trimmed)
}

// ── Native Automation Loops ───────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoopSourceConfig {
    /// Queue name for `queue_consumer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
    /// Adapter name for `adapter_poll`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    /// Optional template/override variables for `adapter_poll`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_vars: Option<Value>,
    /// Cursor scope key for `adapter_poll` (defaults to `"default"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_scope: Option<String>,
    /// Paths to watch for `file_watch`.
    #[serde(default)]
    pub watch_paths: Vec<String>,
    /// Glob patterns for `file_watch`.
    #[serde(default)]
    pub watch_globs: Vec<String>,
    #[serde(default)]
    pub recursive: bool,
    /// Target agent/pane for `agent_watch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_target: Option<String>,
    /// Optional declarative filter AST.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<FilterExpr>,
    /// Optional declarative transform AST.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<TransformSpec>,
    #[serde(default)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoopActionConfig {
    /// Action kind: `"route"` | `"queue_push"` | `"adapter_invoke"` | `"agent_message"` | `"bundle_run"` | `"noop"`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_queue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_template: Option<String>,
    #[serde(default)]
    pub deliver_when_idle: bool,
    #[serde(default)]
    pub wake_agent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_version: Option<String>,
    #[serde(default)]
    pub routes: Vec<RouteRule>,
    #[serde(default)]
    pub route_match_mode: RouteMatchMode,
    /// Optional declarative transform applied to the payload before executing this action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<TransformSpec>,
    #[serde(default)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeLoopConfig {
    pub loop_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub origin_machine_id: String,
    #[serde(default = "default_namespace")]
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_seat_id: Option<String>,
    /// `"queue_consumer"` | `"adapter_poll"` | `"file_watch"` | `"agent_watch"`
    pub kind: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron_expr: Option<String>,
    /// Clamped to `1..=32`.
    #[serde(default = "default_one_u32")]
    pub max_concurrency: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_per_min: Option<u32>,
    /// Clamped to `1..=50`.
    #[serde(default = "default_one_u32")]
    pub batch_size: u32,
    #[serde(default)]
    pub idle_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_iterations: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default = "default_backoff_base_ms")]
    pub backoff_base_ms: u64,
    #[serde(default = "default_backoff_max_ms")]
    pub backoff_max_ms: u64,
    #[serde(default = "default_circuit_breaker_threshold")]
    pub circuit_breaker_threshold: u32,
    #[serde(default)]
    pub source: LoopSourceConfig,
    #[serde(default)]
    pub action: LoopActionConfig,
    // Runtime counters & timestamps
    #[serde(default)]
    pub iterations: u64,
    #[serde(default)]
    pub total_runs: u64,
    #[serde(default)]
    pub total_successes: u64,
    #[serde(default)]
    pub total_errors: u64,
    #[serde(default)]
    pub consecutive_errors: u32,
    #[serde(default)]
    pub circuit_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NativeLoopUpsertInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub owner_seat_id: Option<String>,
    pub kind: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub paused: Option<bool>,
    #[serde(default)]
    pub interval_ms: Option<u64>,
    #[serde(default)]
    pub cron_expr: Option<String>,
    #[serde(default)]
    pub max_concurrency: Option<u32>,
    #[serde(default)]
    pub rate_limit_per_min: Option<u32>,
    #[serde(default)]
    pub batch_size: Option<u32>,
    #[serde(default)]
    pub idle_only: Option<bool>,
    #[serde(default)]
    pub max_iterations: Option<u64>,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    #[serde(default)]
    pub backoff_base_ms: Option<u64>,
    #[serde(default)]
    pub backoff_max_ms: Option<u64>,
    #[serde(default)]
    pub circuit_breaker_threshold: Option<u32>,
    /// Optional top-level declarative filter merged into `source.filter` if `source.filter` is omitted.
    #[serde(default)]
    pub filter: Option<FilterExpr>,
    /// Optional top-level declarative transform merged into `source.transform` if `source.transform` is omitted.
    #[serde(default)]
    pub transform: Option<TransformSpec>,
    #[serde(default)]
    pub source: LoopSourceConfig,
    #[serde(default)]
    pub action: LoopActionConfig,
}

fn validate_loop_source(source: &LoopSourceConfig) -> Result<(), StorageError> {
    if let Some(ref q) = source.queue {
        let _ = normalize_queue_name(q)?;
    }
    if let Some(ref a) = source.adapter {
        let _ = normalize_adapter_name(a)?;
    }
    if source.watch_paths.len() > 64 {
        return Err(StorageError::InvalidInput(
            "loop source.watch_paths cannot exceed 64 entries".into(),
        ));
    }
    for p in &source.watch_paths {
        if p.trim().is_empty() || p.len() > 1024 || has_ctl(p) {
            return Err(StorageError::InvalidInput(format!(
                "invalid loop watch path '{p}'"
            )));
        }
    }
    if source.watch_globs.len() > 64 {
        return Err(StorageError::InvalidInput(
            "loop source.watch_globs cannot exceed 64 entries".into(),
        ));
    }
    if let Some(ref f) = source.filter {
        validate_filter_expr(f)?;
    }
    if let Some(ref t) = source.transform {
        validate_transform_spec(t)?;
    }
    Ok(())
}

fn validate_loop_action(action: &LoopActionConfig) -> Result<(), StorageError> {
    if let Some(ref tq) = action.target_queue {
        validate_target_queue_ref(tq)?;
    }
    if let Some(ref a) = action.adapter {
        let _ = normalize_adapter_name(a)?;
    }
    if let Some(prio) = action.priority
        && !(-100..=100).contains(&prio)
    {
        return Err(StorageError::InvalidInput(format!(
            "loop action priority {prio} out of bounds (-100..=100)"
        )));
    }
    if !action.routes.is_empty() {
        validate_route_rules(&action.routes)?;
    }
    if let Some(ref t) = action.transform {
        validate_transform_spec(t)?;
    }
    Ok(())
}

pub fn upsert_native_loop(
    ks_loops: &Keyspace,
    default_machine_id: &str,
    input: &NativeLoopUpsertInput,
) -> Result<NativeLoopConfig, StorageError> {
    let name = normalize_loop_name(&input.name)?;
    let kind = input.kind.trim().to_ascii_lowercase();
    if !NATIVE_LOOP_KINDS.contains(&kind.as_str()) {
        return Err(StorageError::InvalidInput(format!(
            "invalid loop kind '{}': expected one of {:?}",
            input.kind, NATIVE_LOOP_KINDS
        )));
    }
    let cron_expr = opt_clean(input.cron_expr.as_deref());
    let next_run_from_cron = if let Some(ref expr) = cron_expr {
        let parsed = ParsedCron::parse(expr).map_err(StorageError::InvalidInput)?;
        parsed
            .next_after(UtcDateTime::now())
            .map(|dt| dt.to_rfc3339())
    } else {
        None
    };

    let mut merged_source = input.source.clone();
    if merged_source.filter.is_none() && input.filter.is_some() {
        merged_source.filter = input.filter.clone();
    }
    if merged_source.transform.is_none() && input.transform.is_some() {
        merged_source.transform = input.transform.clone();
    }

    validate_loop_source(&merged_source)?;
    validate_loop_action(&input.action)?;

    let existing = ks_loops
        .get(&name)?
        .and_then(|b| serde_json::from_slice::<NativeLoopConfig>(&b).ok());

    let namespace = match input.namespace.as_deref() {
        Some(ns) => normalize_namespace(ns)?,
        None => existing
            .as_ref()
            .map(|e| e.namespace.clone())
            .unwrap_or_else(default_namespace),
    };
    let owner_seat_id = match input.owner_seat_id.as_deref() {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let t = raw.trim();
            if t.len() > 128 || has_ctl(t) {
                return Err(StorageError::InvalidInput("invalid owner_seat_id".into()));
            }
            Some(t.to_string())
        }
        None => existing.as_ref().and_then(|e| e.owner_seat_id.clone()),
    };

    let backoff_base_ms = input
        .backoff_base_ms
        .or_else(|| existing.as_ref().map(|e| e.backoff_base_ms))
        .unwrap_or(default_backoff_base_ms())
        .clamp(100, 600_000);
    let backoff_max_ms = input
        .backoff_max_ms
        .or_else(|| existing.as_ref().map(|e| e.backoff_max_ms))
        .unwrap_or(default_backoff_max_ms())
        .clamp(backoff_base_ms, 86_400_000);

    let now = now_rfc3339();
    let cfg = NativeLoopConfig {
        loop_id: existing
            .as_ref()
            .map(|e| e.loop_id.clone())
            .unwrap_or_else(|| format!("lp_{}", Uuid::now_v7().simple())),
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
        namespace,
        owner_seat_id,
        kind,
        enabled: input
            .enabled
            .or_else(|| existing.as_ref().map(|e| e.enabled))
            .unwrap_or(true),
        paused: input
            .paused
            .or_else(|| existing.as_ref().map(|e| e.paused))
            .unwrap_or(false),
        interval_ms: input
            .interval_ms
            .or_else(|| existing.as_ref().and_then(|e| e.interval_ms))
            .map(|ms| ms.clamp(250, 86_400_000)),
        cron_expr,
        max_concurrency: input
            .max_concurrency
            .or_else(|| existing.as_ref().map(|e| e.max_concurrency))
            .unwrap_or(1)
            .clamp(1, 32),
        rate_limit_per_min: input
            .rate_limit_per_min
            .or_else(|| existing.as_ref().and_then(|e| e.rate_limit_per_min))
            .map(|r| r.clamp(1, 60_000)),
        batch_size: input
            .batch_size
            .or_else(|| existing.as_ref().map(|e| e.batch_size))
            .unwrap_or(1)
            .clamp(1, 50),
        idle_only: input
            .idle_only
            .or_else(|| existing.as_ref().map(|e| e.idle_only))
            .unwrap_or(false),
        max_iterations: input
            .max_iterations
            .or_else(|| existing.as_ref().and_then(|e| e.max_iterations)),
        expires_at_ms: input
            .expires_at_ms
            .or_else(|| existing.as_ref().and_then(|e| e.expires_at_ms)),
        backoff_base_ms,
        backoff_max_ms,
        circuit_breaker_threshold: input
            .circuit_breaker_threshold
            .or_else(|| existing.as_ref().map(|e| e.circuit_breaker_threshold))
            .unwrap_or(default_circuit_breaker_threshold())
            .clamp(1, 1_000),
        source: merged_source,
        action: input.action.clone(),
        iterations: existing.as_ref().map(|e| e.iterations).unwrap_or(0),
        total_runs: existing.as_ref().map(|e| e.total_runs).unwrap_or(0),
        total_successes: existing.as_ref().map(|e| e.total_successes).unwrap_or(0),
        total_errors: existing.as_ref().map(|e| e.total_errors).unwrap_or(0),
        consecutive_errors: existing.as_ref().map(|e| e.consecutive_errors).unwrap_or(0),
        circuit_open: existing.as_ref().map(|e| e.circuit_open).unwrap_or(false),
        backoff_until_ms: existing.as_ref().and_then(|e| e.backoff_until_ms),
        last_run_at: existing.as_ref().and_then(|e| e.last_run_at.clone()),
        last_success_at: existing.as_ref().and_then(|e| e.last_success_at.clone()),
        last_error: existing.as_ref().and_then(|e| e.last_error.clone()),
        next_run_at: next_run_from_cron.or_else(|| existing.as_ref().and_then(|e| e.next_run_at.clone())),
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    ks_loops.insert(&cfg.name, serde_json::to_vec(&cfg)?)?;
    Ok(cfg)
}

pub fn save_native_loop(
    ks_loops: &Keyspace,
    cfg: &NativeLoopConfig,
) -> Result<(), StorageError> {
    let name = normalize_loop_name(&cfg.name)?;
    ks_loops.insert(name, serde_json::to_vec(cfg)?)?;
    Ok(())
}

pub fn get_native_loop(
    ks_loops: &Keyspace,
    name: &str,
) -> Result<NativeLoopConfig, StorageError> {
    let norm = normalize_loop_name(name)?;
    let Some(bytes) = ks_loops.get(&norm)? else {
        return Err(StorageError::NotFound(format!(
            "native loop '{norm}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_native_loops(ks_loops: &Keyspace) -> Result<Vec<NativeLoopConfig>, StorageError> {
    let mut rows = decode_ks_all::<NativeLoopConfig>(ks_loops)?;
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

pub fn set_native_loop_paused(
    ks_loops: &Keyspace,
    name: &str,
    paused: bool,
) -> Result<NativeLoopConfig, StorageError> {
    let mut cfg = get_native_loop(ks_loops, name)?;
    cfg.paused = paused;
    if !paused {
        cfg.circuit_open = false;
        cfg.consecutive_errors = 0;
        cfg.backoff_until_ms = None;
    }
    cfg.updated_at = now_rfc3339();
    ks_loops.insert(&cfg.name, serde_json::to_vec(&cfg)?)?;
    Ok(cfg)
}

pub fn set_native_loop_enabled(
    ks_loops: &Keyspace,
    name: &str,
    enabled: bool,
) -> Result<NativeLoopConfig, StorageError> {
    let mut cfg = get_native_loop(ks_loops, name)?;
    cfg.enabled = enabled;
    if enabled
        && let Some(ref expr) = cfg.cron_expr
    {
        cfg.next_run_at = ParsedCron::parse(expr)
            .ok()
            .and_then(|p| p.next_after(UtcDateTime::now()))
            .map(|dt| dt.to_rfc3339());
    }
    cfg.updated_at = now_rfc3339();
    ks_loops.insert(&cfg.name, serde_json::to_vec(&cfg)?)?;
    Ok(cfg)
}

pub fn delete_native_loop(ks_loops: &Keyspace, name: &str) -> Result<bool, StorageError> {
    let norm = normalize_loop_name(name)?;
    if ks_loops.get(&norm)?.is_none() {
        return Ok(false);
    }
    ks_loops.remove(&norm)?;
    Ok(true)
}

/// Pauses all non-paused native loops owned by `seat_id` (matching via `seat_id_matches` or
/// canonical seat slug). Returns the number of loops paused.
pub fn pause_loops_for_owner_seat(
    ks_loops: &Keyspace,
    seat_id: &str,
) -> Result<usize, StorageError> {
    let target = seat_id.trim();
    if target.is_empty() {
        return Ok(0);
    }
    let target_slug = canonical_seat_slug(target);
    let now = now_rfc3339();
    let mut paused_count = 0usize;
    for mut cfg in decode_ks_all::<NativeLoopConfig>(ks_loops)? {
        if cfg.paused {
            continue;
        }
        let matches_owner = cfg.owner_seat_id.as_deref().is_some_and(|owner| {
            seat_id_matches(Some(owner), target)
                || (!target_slug.is_empty() && canonical_seat_slug(owner) == target_slug)
        });
        if matches_owner {
            cfg.paused = true;
            cfg.updated_at = now.clone();
            ks_loops.insert(&cfg.name, serde_json::to_vec(&cfg)?)?;
            paused_count += 1;
        }
    }
    Ok(paused_count)
}

// ── Native Loop Run Logs ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeLoopRunLog {
    pub run_id: String,
    pub loop_name: String,
    pub loop_id: String,
    pub kind: String,
    pub origin_machine_id: String,
    pub started_at: String,
    pub started_at_ms: i64,
    pub ended_at: String,
    pub duration_ms: u64,
    pub outcome: String,
    #[serde(default)]
    pub items_in: u64,
    #[serde(default)]
    pub items_out: u64,
    #[serde(default)]
    pub jobs_enqueued: u64,
    #[serde(default)]
    pub jobs_acked: u64,
    #[serde(default)]
    pub jobs_nacked: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

fn loop_run_key(loop_name: &str, started_at_ms: i64, run_id: &str) -> String {
    let ts = u64::try_from(started_at_ms.max(0)).unwrap_or(0);
    format!("{loop_name}\0{ts:020}\0{run_id}")
}

pub fn record_loop_run_log(
    ks_runs: &Keyspace,
    log: &NativeLoopRunLog,
) -> Result<NativeLoopRunLog, StorageError> {
    let norm_loop = normalize_loop_name(&log.loop_name)?;
    let mut rec = log.clone();
    rec.loop_name = norm_loop.clone();
    if rec.run_id.trim().is_empty() {
        rec.run_id = format!("lpr_{}", Uuid::now_v7().simple());
    }
    if rec.started_at_ms <= 0 {
        rec.started_at_ms = now_epoch_ms();
    }
    if rec.started_at.trim().is_empty() {
        rec.started_at = now_rfc3339();
    }
    if rec.ended_at.trim().is_empty() {
        rec.ended_at = now_rfc3339();
    }
    rec.error = rec
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(4096).collect());
    rec.summary = rec
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(2048).collect());

    let key = loop_run_key(&rec.loop_name, rec.started_at_ms, &rec.run_id);
    ks_runs.insert(key, serde_json::to_vec(&rec)?)?;

    // Enforce per-loop roll-off (max 200 per loop) immediately
    let prefix = format!("{norm_loop}\0");
    let mut keys: Vec<Vec<u8>> = Vec::new();
    for guard in ks_runs.prefix(&prefix) {
        keys.push(guard.key()?.to_vec());
    }
    if keys.len() > MAX_LOOP_RUN_LOGS_PER_LOOP {
        let excess = keys.len() - MAX_LOOP_RUN_LOGS_PER_LOOP;
        for old_k in keys.into_iter().take(excess) {
            ks_runs.remove(old_k)?;
        }
    }

    Ok(rec)
}

pub fn list_loop_run_logs(
    ks_runs: &Keyspace,
    loop_name_opt: Option<&str>,
    limit: usize,
) -> Result<Vec<NativeLoopRunLog>, StorageError> {
    let mut rows = if let Some(ln) = loop_name_opt.map(str::trim).filter(|s| !s.is_empty()) {
        let norm = normalize_loop_name(ln)?;
        decode_ks_prefix::<NativeLoopRunLog>(ks_runs, &format!("{norm}\0"))?
    } else {
        decode_ks_all::<NativeLoopRunLog>(ks_runs)?
    };
    rows.sort_by(|a, b| {
        b.started_at_ms
            .cmp(&a.started_at_ms)
            .then_with(|| b.run_id.cmp(&a.run_id))
    });
    let cap = limit.clamp(1, 1000);
    rows.truncate(cap);
    Ok(rows)
}

/// Prunes native loop run logs exceeding the 7-day TTL, >200 per loop, or >20,000 globally,
/// and triggers `major_compact()` when any entries are pruned.
pub fn prune_loop_run_logs(ks_runs: &Keyspace) -> Result<usize, StorageError> {
    let cutoff_ms = now_epoch_ms().saturating_sub(LOOP_RUN_LOG_TTL_MS);
    let mut to_remove: Vec<Vec<u8>> = Vec::new();
    let mut per_loop: HashMap<String, Vec<(i64, String, Vec<u8>)>> = HashMap::new();

    for guard in ks_runs.iter() {
        let (k, v) = guard.into_inner()?;
        match serde_json::from_slice::<NativeLoopRunLog>(&v) {
            Ok(log) => {
                if log.started_at_ms <= cutoff_ms {
                    to_remove.push(k.to_vec());
                } else {
                    per_loop
                        .entry(log.loop_name)
                        .or_default()
                        .push((log.started_at_ms, log.run_id, k.to_vec()));
                }
            }
            Err(_) => {
                to_remove.push(k.to_vec());
            }
        }
    }

    let mut global_survivors: Vec<(i64, String, Vec<u8>)> = Vec::new();
    for (_loop_name, mut entries) in per_loop {
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        if entries.len() > MAX_LOOP_RUN_LOGS_PER_LOOP {
            for (_, _, k) in entries.drain(MAX_LOOP_RUN_LOGS_PER_LOOP..) {
                to_remove.push(k);
            }
        }
        global_survivors.extend(entries);
    }

    if global_survivors.len() > MAX_LOOP_RUN_LOGS_GLOBAL {
        global_survivors.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (_, _, k) in global_survivors.drain(MAX_LOOP_RUN_LOGS_GLOBAL..) {
            to_remove.push(k);
        }
    }

    let pruned = to_remove.len();
    for k in to_remove {
        ks_runs.remove(k)?;
    }
    if pruned > 0 && ks_runs.table_count() > 0 {
        let _ = ks_runs.major_compact();
    }
    Ok(pruned)
}

// ── Adapter Cursor State ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdapterCursorState {
    pub adapter_name: String,
    pub scope_key: String,
    pub origin_machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high_water_mark_ms: Option<i64>,
    #[serde(default)]
    pub checkpoint_data: Value,
    #[serde(default)]
    pub consecutive_errors: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_polled_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<String>,
    pub updated_at: String,
}

fn normalize_cursor_scope(raw: &str) -> Result<String, StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok("default".to_string());
    }
    if trimmed.len() > 128 || has_ctl(trimmed) {
        return Err(StorageError::InvalidInput(
            "adapter cursor scope_key invalid (max 128 chars, no control characters)".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn cursor_key(adapter_name: &str, scope_key: &str) -> String {
    format!("{adapter_name}\0{scope_key}")
}

pub fn get_adapter_cursor(
    ks_cursors: &Keyspace,
    adapter_name: &str,
    scope_key: &str,
) -> Result<Option<AdapterCursorState>, StorageError> {
    let norm_adapter = normalize_adapter_name(adapter_name)?;
    let norm_scope = normalize_cursor_scope(scope_key)?;
    match ks_cursors.get(cursor_key(&norm_adapter, &norm_scope))? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        None => Ok(None),
    }
}

pub fn upsert_adapter_cursor(
    ks_cursors: &Keyspace,
    default_machine_id: &str,
    state: &AdapterCursorState,
) -> Result<AdapterCursorState, StorageError> {
    let norm_adapter = normalize_adapter_name(&state.adapter_name)?;
    let norm_scope = normalize_cursor_scope(&state.scope_key)?;
    let checkpoint = if state.checkpoint_data.is_null() {
        json!({})
    } else {
        state.checkpoint_data.clone()
    };
    if serde_json::to_vec(&checkpoint)?.len() > MAX_CURSOR_CHECKPOINT_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "adapter cursor checkpoint_data exceeds maximum size of {MAX_CURSOR_CHECKPOINT_BYTES} bytes"
        )));
    }
    let mut rec = state.clone();
    rec.adapter_name = norm_adapter.clone();
    rec.scope_key = norm_scope.clone();
    if rec.origin_machine_id.trim().is_empty() {
        rec.origin_machine_id = default_machine_id.to_string();
    }
    rec.checkpoint_data = checkpoint;
    rec.updated_at = now_rfc3339();
    ks_cursors.insert(
        cursor_key(&norm_adapter, &norm_scope),
        serde_json::to_vec(&rec)?,
    )?;
    Ok(rec)
}

pub fn reset_adapter_cursor(
    ks_cursors: &Keyspace,
    adapter_name: &str,
    scope_key: &str,
) -> Result<bool, StorageError> {
    let norm_adapter = normalize_adapter_name(adapter_name)?;
    let norm_scope = normalize_cursor_scope(scope_key)?;
    let key = cursor_key(&norm_adapter, &norm_scope);
    if ks_cursors.get(&key)?.is_none() {
        return Ok(false);
    }
    ks_cursors.remove(key)?;
    Ok(true)
}

// ── Inbound Webhooks & Replay Protection ──────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    pub webhook_id: String,
    pub slug: String,
    #[serde(default)]
    pub description: String,
    pub origin_machine_id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `"hmac_sha256"` | `"bearer"` | `"header"` | `"none"`
    #[serde(default = "default_webhook_auth_mode")]
    pub auth_mode: String,
    /// `"github"` | `"stripe"` | `"hex"` | `"base64"`
    #[serde(default = "default_webhook_auth_format")]
    pub auth_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_header: Option<String>,
    #[serde(default = "default_max_skew_secs")]
    pub max_skew_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id_header: Option<String>,
    #[serde(default = "default_replay_ttl_secs")]
    pub replay_ttl_secs: u64,
    #[serde(default)]
    pub expose_via_hub: bool,
    #[serde(default)]
    pub allow_unauthenticated_remote: bool,
    #[serde(default)]
    pub allow_raw_body: bool,
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract_path: Option<String>,
    #[serde(default)]
    pub split_array: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<FilterExpr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<TransformSpec>,
    #[serde(default)]
    pub routes: Vec<RouteRule>,
    #[serde(default)]
    pub route_match_mode: RouteMatchMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_queue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WebhookUpsertInput {
    pub slug: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub auth_mode: Option<String>,
    #[serde(default, alias = "hmac_format")]
    pub auth_format: Option<String>,
    #[serde(default, alias = "secret_ref")]
    pub secret_name: Option<String>,
    #[serde(default)]
    pub signature_header: Option<String>,
    #[serde(default)]
    pub signature_prefix: Option<String>,
    #[serde(default)]
    pub timestamp_header: Option<String>,
    #[serde(default)]
    pub max_skew_secs: Option<u64>,
    #[serde(default)]
    pub delivery_id_header: Option<String>,
    #[serde(default)]
    pub replay_ttl_secs: Option<u64>,
    #[serde(default)]
    pub expose_via_hub: Option<bool>,
    #[serde(default)]
    pub allow_unauthenticated_remote: Option<bool>,
    #[serde(default)]
    pub allow_raw_body: Option<bool>,
    #[serde(default)]
    pub max_body_bytes: Option<usize>,
    #[serde(default)]
    pub payload_schema: Option<Value>,
    #[serde(default)]
    pub extract_path: Option<String>,
    #[serde(default)]
    pub split_array: Option<bool>,
    #[serde(default)]
    pub filter: Option<FilterExpr>,
    #[serde(default)]
    pub transform: Option<TransformSpec>,
    #[serde(default)]
    pub routes: Vec<RouteRule>,
    #[serde(default)]
    pub route_match_mode: RouteMatchMode,
    #[serde(default)]
    pub target_queue: Option<String>,
    #[serde(default)]
    pub job_type: Option<String>,
    #[serde(default)]
    pub idempotency_field: Option<String>,
    #[serde(default)]
    pub priority: Option<i32>,
}

pub fn upsert_webhook(
    ks_webhooks: &Keyspace,
    default_machine_id: &str,
    input: &WebhookUpsertInput,
) -> Result<WebhookConfig, StorageError> {
    let slug = normalize_webhook_slug(&input.slug)?;
    let existing = ks_webhooks
        .get(&slug)?
        .and_then(|b| serde_json::from_slice::<WebhookConfig>(&b).ok());

    let auth_mode = input
        .auth_mode
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .or_else(|| existing.as_ref().map(|e| e.auth_mode.clone()))
        .unwrap_or_else(default_webhook_auth_mode);
    if !WEBHOOK_AUTH_MODES.contains(&auth_mode.as_str()) {
        return Err(StorageError::InvalidInput(format!(
            "invalid webhook auth_mode '{auth_mode}': expected one of {:?}",
            WEBHOOK_AUTH_MODES
        )));
    }
    let auth_format = input
        .auth_format
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .or_else(|| existing.as_ref().map(|e| e.auth_format.clone()))
        .unwrap_or_else(default_webhook_auth_format);
    if !WEBHOOK_AUTH_FORMATS.contains(&auth_format.as_str()) {
        return Err(StorageError::InvalidInput(format!(
            "invalid webhook auth_format '{auth_format}': expected one of {:?}",
            WEBHOOK_AUTH_FORMATS
        )));
    }

    let secret_name = match opt_clean(input.secret_name.as_deref()) {
        Some(s) => Some(normalize_secret_name(&s)?),
        None => existing.as_ref().and_then(|e| e.secret_name.clone()),
    };
    if auth_mode != "none" && secret_name.is_none() {
        return Err(StorageError::InvalidInput(format!(
            "webhook auth_mode '{auth_mode}' requires 'secret_name' referencing a Vault secret"
        )));
    }

    let signature_header = opt_clean(input.signature_header.as_deref())
        .or_else(|| existing.as_ref().and_then(|e| e.signature_header.clone()));
    if let Some(ref sh) = signature_header {
        validate_http_header_name(sh)?;
    }
    let signature_prefix = opt_clean(input.signature_prefix.as_deref())
        .or_else(|| existing.as_ref().and_then(|e| e.signature_prefix.clone()));
    if let Some(ref sp) = signature_prefix
        && has_ctl(sp)
    {
        return Err(StorageError::InvalidInput(
            "invalid control character in signature_prefix".into(),
        ));
    }
    let timestamp_header = opt_clean(input.timestamp_header.as_deref())
        .or_else(|| existing.as_ref().and_then(|e| e.timestamp_header.clone()));
    if let Some(ref th) = timestamp_header {
        validate_http_header_name(th)?;
    }
    let delivery_id_header = opt_clean(input.delivery_id_header.as_deref())
        .or_else(|| existing.as_ref().and_then(|e| e.delivery_id_header.clone()));
    if let Some(ref dh) = delivery_id_header {
        validate_http_header_name(dh)?;
    }

    if let Some(ref s) = input.payload_schema
        && !s.is_null()
        && !s.is_object()
    {
        return Err(StorageError::InvalidInput(
            "webhook payload_schema must be a JSON Schema object".into(),
        ));
    }
    let extract_path = opt_clean(input.extract_path.as_deref());
    if let Some(ref ep) = extract_path {
        validate_dot_path(ep)?;
    }
    if let Some(ref f) = input.filter {
        validate_filter_expr(f)?;
    }
    if let Some(ref t) = input.transform {
        validate_transform_spec(t)?;
    }
    if !input.routes.is_empty() {
        validate_route_rules(&input.routes)?;
    }
    let target_queue = opt_clean(input.target_queue.as_deref());
    if let Some(ref tq) = target_queue {
        validate_target_queue_ref(tq)?;
    }
    let idempotency_field = opt_clean(input.idempotency_field.as_deref());
    if let Some(ref idf) = idempotency_field {
        validate_dot_path(idf)?;
    }

    let now = now_rfc3339();
    let cfg = WebhookConfig {
        webhook_id: existing
            .as_ref()
            .map(|e| e.webhook_id.clone())
            .unwrap_or_else(|| format!("wh_{}", Uuid::now_v7().simple())),
        slug: slug.clone(),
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
        enabled: input
            .enabled
            .or_else(|| existing.as_ref().map(|e| e.enabled))
            .unwrap_or(true),
        auth_mode,
        auth_format,
        secret_name,
        signature_header,
        signature_prefix,
        timestamp_header,
        max_skew_secs: input
            .max_skew_secs
            .or_else(|| existing.as_ref().map(|e| e.max_skew_secs))
            .unwrap_or(default_max_skew_secs())
            .clamp(10, 3_600),
        delivery_id_header,
        replay_ttl_secs: input
            .replay_ttl_secs
            .or_else(|| existing.as_ref().map(|e| e.replay_ttl_secs))
            .unwrap_or(default_replay_ttl_secs())
            .clamp(60, 7 * 86_400),
        expose_via_hub: input
            .expose_via_hub
            .or_else(|| existing.as_ref().map(|e| e.expose_via_hub))
            .unwrap_or(false),
        allow_unauthenticated_remote: input
            .allow_unauthenticated_remote
            .or_else(|| existing.as_ref().map(|e| e.allow_unauthenticated_remote))
            .unwrap_or(false),
        allow_raw_body: input
            .allow_raw_body
            .or_else(|| existing.as_ref().map(|e| e.allow_raw_body))
            .unwrap_or(false),
        max_body_bytes: input
            .max_body_bytes
            .or_else(|| existing.as_ref().map(|e| e.max_body_bytes))
            .unwrap_or(default_max_body_bytes())
            .clamp(1024, MAX_WEBHOOK_BODY_BYTES_CAP),
        payload_schema: input.payload_schema.clone().filter(|v| v.is_object()),
        extract_path,
        split_array: input
            .split_array
            .or_else(|| existing.as_ref().map(|e| e.split_array))
            .unwrap_or(false),
        filter: input.filter.clone(),
        transform: input.transform.clone(),
        routes: input.routes.clone(),
        route_match_mode: input.route_match_mode,
        target_queue,
        job_type: opt_clean(input.job_type.as_deref()),
        idempotency_field,
        priority: input.priority.map(|p| p.clamp(-100, 100)),
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    ks_webhooks.insert(&cfg.slug, serde_json::to_vec(&cfg)?)?;
    Ok(cfg)
}

pub fn get_webhook(ks_webhooks: &Keyspace, slug: &str) -> Result<WebhookConfig, StorageError> {
    let norm = normalize_webhook_slug(slug)?;
    let Some(bytes) = ks_webhooks.get(&norm)? else {
        return Err(StorageError::NotFound(format!("webhook '{norm}' not found")));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_webhooks(ks_webhooks: &Keyspace) -> Result<Vec<WebhookConfig>, StorageError> {
    let mut rows = decode_ks_all::<WebhookConfig>(ks_webhooks)?;
    rows.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(rows)
}

pub fn delete_webhook(ks_webhooks: &Keyspace, slug: &str) -> Result<bool, StorageError> {
    let norm = normalize_webhook_slug(slug)?;
    if ks_webhooks.get(&norm)?.is_none() {
        return Ok(false);
    }
    ks_webhooks.remove(&norm)?;
    Ok(true)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WebhookReplayNonce {
    expires_at_ms: i64,
}

fn nonce_key(slug: &str, nonce: &str) -> String {
    format!("{slug}\0{nonce}")
}

/// Checks whether `(slug, nonce)` has been seen within its TTL window.
/// Returns `Ok(true)` if fresh (and records it with `ttl_secs`), or `Ok(false)` if replayed.
pub fn check_and_record_webhook_nonce(
    ks_nonces: &Keyspace,
    slug: &str,
    nonce: &str,
    ttl_secs: u64,
) -> Result<bool, StorageError> {
    let norm_slug = normalize_webhook_slug(slug)?;
    let clean_nonce = nonce.trim();
    if clean_nonce.is_empty() || clean_nonce.len() > 256 || has_ctl(clean_nonce) {
        return Err(StorageError::InvalidInput(
            "webhook replay nonce must be 1..=256 printable characters".into(),
        ));
    }
    let now_ms = now_epoch_ms();
    let key = nonce_key(&norm_slug, clean_nonce);
    if let Some(bytes) = ks_nonces.get(&key)?
        && let Ok(existing) = serde_json::from_slice::<WebhookReplayNonce>(&bytes)
        && existing.expires_at_ms > now_ms
    {
        return Ok(false);
    }
    let eff_ttl_ms = i64::try_from(ttl_secs.clamp(1, 7 * 86_400).saturating_mul(1000))
        .unwrap_or(86_400_000);
    let rec = WebhookReplayNonce {
        expires_at_ms: now_ms.saturating_add(eff_ttl_ms),
    };
    ks_nonces.insert(key, serde_json::to_vec(&rec)?)?;
    Ok(true)
}

/// Prunes expired webhook replay nonces and triggers `major_compact()` when any were removed.
pub fn prune_webhook_nonces(ks_nonces: &Keyspace) -> Result<usize, StorageError> {
    let now_ms = now_epoch_ms();
    let mut expired_keys: Vec<Vec<u8>> = Vec::new();
    for guard in ks_nonces.iter() {
        let (k, v) = guard.into_inner()?;
        let is_expired = match serde_json::from_slice::<WebhookReplayNonce>(&v) {
            Ok(rec) => rec.expires_at_ms <= now_ms,
            Err(_) => true,
        };
        if is_expired {
            expired_keys.push(k.to_vec());
        }
    }
    let pruned = expired_keys.len();
    for k in expired_keys {
        ks_nonces.remove(k)?;
    }
    if pruned > 0 && ks_nonces.table_count() > 0 {
        let _ = ks_nonces.major_compact();
    }
    Ok(pruned)
}

// ── Declarative Flow Specs ────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowSpec {
    pub flow_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub origin_machine_id: String,
    #[serde(default = "default_namespace")]
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_seat_id: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_version_one")]
    pub version: u64,
    #[serde(default)]
    pub manifest: Value,
    #[serde(default)]
    pub managed_queues: Vec<String>,
    #[serde(default)]
    pub managed_adapters: Vec<String>,
    #[serde(default)]
    pub managed_webhooks: Vec<String>,
    #[serde(default)]
    pub managed_loops: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FlowUpsertInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub owner_seat_id: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub manifest: Value,
    #[serde(default)]
    pub managed_queues: Vec<String>,
    #[serde(default)]
    pub managed_adapters: Vec<String>,
    #[serde(default)]
    pub managed_webhooks: Vec<String>,
    #[serde(default)]
    pub managed_loops: Vec<String>,
}

pub fn upsert_flow_spec(
    ks_flows: &Keyspace,
    default_machine_id: &str,
    input: &FlowUpsertInput,
) -> Result<FlowSpec, StorageError> {
    let name = normalize_flow_name(&input.name)?;
    let manifest_val = if input.manifest.is_null() {
        json!({})
    } else {
        input.manifest.clone()
    };
    if serde_json::to_vec(&manifest_val)?.len() > MAX_FLOW_MANIFEST_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "flow manifest exceeds maximum size of {MAX_FLOW_MANIFEST_BYTES} bytes"
        )));
    }
    let mut managed_queues = Vec::with_capacity(input.managed_queues.len());
    for q in &input.managed_queues {
        managed_queues.push(normalize_queue_name(q)?);
    }
    let mut managed_adapters = Vec::with_capacity(input.managed_adapters.len());
    for a in &input.managed_adapters {
        managed_adapters.push(normalize_adapter_name(a)?);
    }
    let mut managed_webhooks = Vec::with_capacity(input.managed_webhooks.len());
    for w in &input.managed_webhooks {
        managed_webhooks.push(normalize_webhook_slug(w)?);
    }
    let mut managed_loops = Vec::with_capacity(input.managed_loops.len());
    for l in &input.managed_loops {
        managed_loops.push(normalize_loop_name(l)?);
    }

    let existing = ks_flows
        .get(&name)?
        .and_then(|b| serde_json::from_slice::<FlowSpec>(&b).ok());
    let namespace = match input.namespace.as_deref() {
        Some(ns) => normalize_namespace(ns)?,
        None => existing
            .as_ref()
            .map(|e| e.namespace.clone())
            .unwrap_or_else(default_namespace),
    };
    let owner_seat_id = match input.owner_seat_id.as_deref() {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let t = raw.trim();
            if t.len() > 128 || has_ctl(t) {
                return Err(StorageError::InvalidInput("invalid owner_seat_id".into()));
            }
            Some(t.to_string())
        }
        None => existing.as_ref().and_then(|e| e.owner_seat_id.clone()),
    };

    let now = now_rfc3339();
    let spec = FlowSpec {
        flow_id: existing
            .as_ref()
            .map(|e| e.flow_id.clone())
            .unwrap_or_else(|| format!("flw_{}", Uuid::now_v7().simple())),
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
        namespace,
        owner_seat_id,
        enabled: input
            .enabled
            .or_else(|| existing.as_ref().map(|e| e.enabled))
            .unwrap_or(true),
        version: existing
            .as_ref()
            .map(|e| e.version.saturating_add(1))
            .unwrap_or(1),
        manifest: manifest_val,
        managed_queues,
        managed_adapters,
        managed_webhooks,
        managed_loops,
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    ks_flows.insert(&spec.name, serde_json::to_vec(&spec)?)?;
    Ok(spec)
}

pub fn get_flow_spec(ks_flows: &Keyspace, name: &str) -> Result<FlowSpec, StorageError> {
    let norm = normalize_flow_name(name)?;
    let Some(bytes) = ks_flows.get(&norm)? else {
        return Err(StorageError::NotFound(format!("flow spec '{norm}' not found")));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_flow_specs(ks_flows: &Keyspace) -> Result<Vec<FlowSpec>, StorageError> {
    let mut rows = decode_ks_all::<FlowSpec>(ks_flows)?;
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

pub fn delete_flow_spec(ks_flows: &Keyspace, name: &str) -> Result<bool, StorageError> {
    let norm = normalize_flow_name(name)?;
    if ks_flows.get(&norm)?.is_none() {
        return Ok(false);
    }
    ks_flows.remove(&norm)?;
    Ok(true)
}
