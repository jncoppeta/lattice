use fjall::Keyspace;
use lattice_core::utc::UtcDateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{StorageError, decode_ks_all, decode_ks_prefix};

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

pub const EVAL_DECISION_MODES: &[&str] = &[
    "binary_pass_fail",
    "score_0_1",
    "multi_criteria",
];

/// Hard upper bounds on eval datasets and dataset items to prevent embedded Fjall DoS bloat.
pub const MAX_DATASET_NAME_BYTES: usize = 256;
pub const MAX_DATASET_DESCRIPTION_BYTES: usize = 8 * 1024;
pub const MAX_DATASET_SCHEMA_BYTES: usize = 64 * 1024;
pub const MAX_DATASET_ITEMS_PER_DATASET: usize = 10_000;
pub const MAX_DATASET_ITEM_FIELD_BYTES: usize = 128 * 1024;
pub const MAX_DATASET_ITEM_BYTES: usize = 512 * 1024;

pub fn normalize_decision_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "score_0_1" | "score" | "likert" | "numeric" => "score_0_1",
        "multi_criteria" | "rubric" | "criteria" => "multi_criteria",
        _ => "binary_pass_fail",
    }
}

pub fn normalize_target_scope(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "harness" => "harness",
        "seat" | "pane" => "seat",
        "query" | "filter" => "query",
        _ => "all",
    }
}

pub fn normalize_flag_on(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "below_threshold" | "threshold" => "below_threshold",
        "pass" | "match" | "positive" => "pass",
        _ => "fail",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvalJudgeFallbackEntry {
    pub harness: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalJudgeConfig {
    /// Configured LLM-as-Judge harness (`auto` | `codex` | `opencode` | `claude` | `agy` | `grok` | `cursor-agent` | `mock` | `<profile>`).
    #[serde(default = "default_auto_str")]
    pub harness: String,
    /// Configured LLM-as-Judge model (`auto` or provider model slug).
    #[serde(default = "default_auto_str")]
    pub model: String,
    /// Optional user-ordered fallback pairs tried before automatic provider fallback.
    #[serde(default)]
    pub fallback_chain: Vec<EvalJudgeFallbackEntry>,
    /// Default pass threshold for decision models (`0.0..=1.0`, default `0.7`).
    #[serde(default = "default_pass_threshold")]
    pub pass_threshold: f64,
    /// Default decision mode (`binary_pass_fail` | `score_0_1` | `multi_criteria` | `exact_match`).
    #[serde(default = "default_decision_mode")]
    pub decision_mode: String,
}

fn default_auto_str() -> String {
    "auto".to_string()
}

fn default_pass_threshold() -> f64 {
    0.7
}

fn default_decision_mode() -> String {
    "binary_pass_fail".to_string()
}

impl Default for EvalJudgeConfig {
    fn default() -> Self {
        Self {
            harness: "auto".to_string(),
            model: "auto".to_string(),
            fallback_chain: Vec::new(),
            pass_threshold: 0.7,
            decision_mode: "binary_pass_fail".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvalJudgeStatusSnapshot {
    pub configured_harness: String,
    pub configured_model: String,
    pub effective_harness: String,
    pub effective_model: String,
    pub configured_available: bool,
    pub fallback_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub checked_at: String,
}

fn default_version_one() -> u64 {
    1
}

fn default_active_status() -> String {
    "ACTIVE".to_string()
}

fn default_local_machine() -> String {
    "local".to_string()
}

fn default_evaluator_id() -> String {
    "llm_judge".to_string()
}

fn default_run_mode() -> String {
    "retroactive".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalDataset {
    pub dataset_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `"manual"` | `"traces"` | `"import"` | `"flags"`
    pub source: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional Draft 2020-12 JSON Schema validating each item's `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    /// Optional Draft 2020-12 JSON Schema validating each item's `expected_output`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_output_schema: Option<Value>,
    /// Monotonic append-only dataset version incremented on every item add/update/archive.
    #[serde(default = "default_version_one")]
    pub current_version: u64,
    pub item_count: usize,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvalDatasetCreateInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub input_schema: Option<Value>,
    #[serde(default)]
    pub expected_output_schema: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalDatasetItem {
    pub item_id: String,
    pub dataset_id: String,
    #[serde(default = "default_version_one")]
    pub version: u64,
    /// `"ACTIVE"` | `"ARCHIVED"`
    #[serde(default = "default_active_status")]
    pub status: String,
    #[serde(default = "default_local_machine")]
    pub origin_machine_id: String,
    pub input: String,
    /// Optional per-item pass/fail check criteria (e.g. in a 100-test dataset where each test defines its own check).
    #[serde(
        default,
        alias = "check_message",
        alias = "pass_criteria",
        skip_serializing_if = "Option::is_none"
    )]
    pub check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    /// Canonical whole-trace `TraceEnvelope` snapshot so datasets survive `<=7d` trace pruning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub metadata: Value,
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvalDatasetItemInput {
    pub input: String,
    #[serde(default, alias = "check_message", alias = "pass_criteria")]
    pub check: Option<String>,
    #[serde(default)]
    pub expected_output: Option<String>,
    #[serde(default)]
    pub actual_output: Option<String>,
    #[serde(default)]
    pub reference_context: Option<String>,
    #[serde(default)]
    pub origin_machine_id: Option<String>,
    #[serde(default)]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub span_id: Option<String>,
    #[serde(default)]
    pub trajectory: Option<Value>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvalDatasetItemUpdateInput {
    #[serde(default)]
    pub input: Option<String>,
    #[serde(default, alias = "check_message", alias = "pass_criteria")]
    pub check: Option<String>,
    #[serde(default)]
    pub expected_output: Option<String>,
    #[serde(default)]
    pub actual_output: Option<String>,
    #[serde(default)]
    pub reference_context: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalRunRecord {
    pub eval_run_id: String,
    pub name: String,
    pub dataset_id: String,
    pub dataset_name: String,
    /// Pinned dataset version at run start so later item edits never corrupt historical baselines.
    #[serde(default = "default_version_one")]
    pub dataset_version: u64,
    /// `"retroactive"` (judge captured outputs) | `"experiment"` (active replay against target harness/model)
    #[serde(default = "default_run_mode")]
    pub run_mode: String,
    /// `"queued"` | `"running"` | `"completed"` | `"failed"` | `"cancelled"` | `"interrupted"` | `"budget_stopped"`
    pub status: String,
    pub decision_mode: String,
    pub rubric: String,
    pub pass_threshold: f64,
    pub configured_judge_harness: String,
    pub configured_judge_model: String,
    pub effective_judge_harness: String,
    pub effective_judge_model: String,
    pub fallback_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(default)]
    pub self_judge_warning: bool,
    /// Experiment provenance fields
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    #[serde(default)]
    pub target_machines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_judge_cost_usd: Option<f64>,
    #[serde(default)]
    pub peer_status: Value,
    #[serde(default)]
    pub evaluators: Value,
    pub total_items: usize,
    pub evaluated_items: usize,
    pub passed_items: usize,
    pub failed_items: usize,
    #[serde(default)]
    pub flagged_items: usize,
    pub error_items: usize,
    /// Incremental O(1) accumulators (eliminates O(N^2) prefix scans on every item!)
    #[serde(default)]
    pub score_sum: f64,
    #[serde(default)]
    pub scored_items: usize,
    pub avg_score: f64,
    pub pass_rate: f64,
    pub total_cost_usd: f64,
    pub total_latency_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalResultRecord {
    pub result_id: String,
    pub eval_run_id: String,
    pub dataset_id: String,
    pub item_id: String,
    #[serde(default = "default_evaluator_id")]
    pub evaluator_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    pub input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_output: Option<String>,
    /// `"pass"` | `"fail"` | `"error"`
    pub decision: String,
    /// Normalized decision score `0.0..=1.0`.
    pub score: f64,
    #[serde(default)]
    pub flagged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_id: Option<String>,
    pub rationale: String,
    #[serde(default)]
    pub criteria_scores: Value,
    pub judge_harness: String,
    pub judge_model: String,
    pub latency_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: String,
}

fn dataset_item_key(dataset_id: &str, item_id: &str) -> String {
    format!("{dataset_id}\0{item_id}")
}

fn dataset_item_version_key(dataset_id: &str, item_id: &str, version: u64) -> String {
    format!("{dataset_id}\0{item_id}\0{version:020}")
}

fn eval_result_key(eval_run_id: &str, item_id: &str, evaluator_id: &str) -> String {
    if evaluator_id.is_empty() || evaluator_id == "llm_judge" {
        format!("{eval_run_id}\0{item_id}")
    } else {
        format!("{eval_run_id}\0{item_id}\0{evaluator_id}")
    }
}

fn validate_against_optional_schema(
    schema_opt: Option<&Value>,
    raw_text: Option<&str>,
    field_label: &str,
) -> Result<(), StorageError> {
    let Some(schema) = schema_opt.filter(|v| v.is_object()) else {
        return Ok(());
    };
    let Some(text) = raw_text.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    // Parse as JSON if possible, otherwise validate as a JSON string using linear-time regex
    let instance: Value = serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()));
    let valid = jsonschema::options()
        .with_pattern_options(jsonschema::PatternOptions::regex().size_limit(2 * 1024 * 1024))
        .build(schema)
        .map(|v| v.is_valid(&instance))
        .unwrap_or(false);
    if !valid {
        return Err(StorageError::InvalidInput(format!(
            "dataset item '{field_label}' failed dataset JSON Schema validation"
        )));
    }
    Ok(())
}

fn validate_dataset_item_field(value: Option<&str>, field_label: &str) -> Result<(), StorageError> {
    if let Some(v) = value
        && v.len() > MAX_DATASET_ITEM_FIELD_BYTES
    {
        return Err(StorageError::InvalidInput(format!(
            "dataset item '{field_label}' exceeds maximum size of {MAX_DATASET_ITEM_FIELD_BYTES} bytes"
        )));
    }
    Ok(())
}

pub fn create_dataset(
    ks_datasets: &Keyspace,
    input: &EvalDatasetCreateInput,
) -> Result<EvalDataset, StorageError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(StorageError::InvalidInput(
            "dataset name cannot be empty".into(),
        ));
    }
    if name.len() > MAX_DATASET_NAME_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "dataset name exceeds maximum size of {MAX_DATASET_NAME_BYTES} bytes"
        )));
    }
    if input.description.trim().len() > MAX_DATASET_DESCRIPTION_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "dataset description exceeds maximum size of {MAX_DATASET_DESCRIPTION_BYTES} bytes"
        )));
    }
    if let Some(ref s) = input.input_schema
        && !s.is_null()
    {
        if !s.is_object() {
            return Err(StorageError::InvalidInput(
                "input_schema must be a JSON Schema object".into(),
            ));
        }
        if serde_json::to_vec(s)?.len() > MAX_DATASET_SCHEMA_BYTES {
            return Err(StorageError::InvalidInput(format!(
                "input_schema exceeds maximum size of {MAX_DATASET_SCHEMA_BYTES} bytes"
            )));
        }
    }
    if let Some(ref s) = input.expected_output_schema
        && !s.is_null()
    {
        if !s.is_object() {
            return Err(StorageError::InvalidInput(
                "expected_output_schema must be a JSON Schema object".into(),
            ));
        }
        if serde_json::to_vec(s)?.len() > MAX_DATASET_SCHEMA_BYTES {
            return Err(StorageError::InvalidInput(format!(
                "expected_output_schema exceeds maximum size of {MAX_DATASET_SCHEMA_BYTES} bytes"
            )));
        }
    }
    let now = now_rfc3339();
    let ds = EvalDataset {
        dataset_id: format!("ds_{}", Uuid::now_v7().simple()),
        name: name.to_string(),
        description: input.description.trim().to_string(),
        source: input
            .source
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("manual")
            .to_string(),
        tags: input
            .tags
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
        input_schema: input.input_schema.clone().filter(|v| v.is_object()),
        expected_output_schema: input.expected_output_schema.clone().filter(|v| v.is_object()),
        current_version: 1,
        item_count: 0,
        created_at: now.clone(),
        updated_at: now,
    };
    ks_datasets.insert(&ds.dataset_id, serde_json::to_vec(&ds)?)?;
    Ok(ds)
}

pub fn get_dataset(ks_datasets: &Keyspace, dataset_id: &str) -> Result<EvalDataset, StorageError> {
    let Some(bytes) = ks_datasets.get(dataset_id)? else {
        return Err(StorageError::NotFound(format!(
            "eval dataset '{dataset_id}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_datasets(ks_datasets: &Keyspace) -> Result<Vec<EvalDataset>, StorageError> {
    let mut rows = decode_ks_all::<EvalDataset>(ks_datasets)?;
    rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(rows)
}

/// Adds items with optional JSON Schema validation, `(origin_machine_id, trace_id, span_id)`
/// deduplication (`dedupe = true` skips already-imported trace items), and append-only
/// `dataset_item_versions` snapshotting. Returns `(updated_dataset, created_items, skipped_dupes)`.
pub fn add_dataset_items_versioned(
    ks_datasets: &Keyspace,
    ks_items: &Keyspace,
    ks_versions: &Keyspace,
    dataset_id: &str,
    items: &[EvalDatasetItemInput],
    dedupe: bool,
    default_machine_id: &str,
) -> Result<(EvalDataset, Vec<EvalDatasetItem>, usize), StorageError> {
    let mut ds = get_dataset(ks_datasets, dataset_id)?;
    let existing_keys: std::collections::HashSet<(String, String, String)> = if dedupe {
        let prefix = format!("{dataset_id}\0");
        decode_ks_prefix::<EvalDatasetItem>(ks_items, &prefix)?
            .into_iter()
            .filter_map(|it| {
                let tid = it.trace_id?;
                let sid = it.span_id.unwrap_or_default();
                Some((it.origin_machine_id, tid, sid))
            })
            .collect()
    } else {
        std::collections::HashSet::new()
    };

    let mut seen_batch = existing_keys;
    let next_ver = ds.current_version.saturating_add(1);
    let now = now_rfc3339();
    let mut prepared: Vec<(EvalDatasetItem, Vec<u8>)> = Vec::with_capacity(items.len());
    let mut skipped_dupes = 0usize;

    for raw in items {
        let inp = raw.input.trim();
        if inp.is_empty() && raw.actual_output.as_deref().unwrap_or("").trim().is_empty() {
            continue;
        }
        validate_dataset_item_field(Some(inp), "input")?;
        validate_dataset_item_field(raw.check.as_deref().map(str::trim), "check")?;
        validate_dataset_item_field(
            raw.expected_output.as_deref().map(str::trim),
            "expected_output",
        )?;
        validate_dataset_item_field(
            raw.actual_output.as_deref().map(str::trim),
            "actual_output",
        )?;
        validate_dataset_item_field(
            raw.reference_context.as_deref().map(str::trim),
            "reference_context",
        )?;
        validate_against_optional_schema(ds.input_schema.as_ref(), Some(inp), "input")?;
        validate_against_optional_schema(
            ds.expected_output_schema.as_ref(),
            raw.expected_output.as_deref(),
            "expected_output",
        )?;

        let origin_mid = raw
            .origin_machine_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_machine_id)
            .to_string();

        if dedupe
            && let Some(ref tid) = raw.trace_id
            && !tid.trim().is_empty()
        {
            let dk = (
                origin_mid.clone(),
                tid.trim().to_string(),
                raw.span_id.as_deref().unwrap_or("").trim().to_string(),
            );
            if !seen_batch.insert(dk) {
                skipped_dupes += 1;
                continue;
            }
        }

        if ds.item_count.saturating_add(prepared.len()) >= MAX_DATASET_ITEMS_PER_DATASET {
            return Err(StorageError::CapacityExceeded(format!(
                "eval dataset '{dataset_id}' reached maximum capacity of {MAX_DATASET_ITEMS_PER_DATASET} items"
            )));
        }

        let item_id = format!("di_{}", Uuid::now_v7().simple());
        let rec = EvalDatasetItem {
            item_id: item_id.clone(),
            dataset_id: dataset_id.to_string(),
            version: next_ver,
            status: "ACTIVE".to_string(),
            origin_machine_id: origin_mid,
            input: inp.to_string(),
            check: raw
                .check
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            expected_output: raw
                .expected_output
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            actual_output: raw
                .actual_output
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            reference_context: raw
                .reference_context
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            trace_id: raw.trace_id.clone(),
            span_id: raw.span_id.clone(),
            trajectory: raw.trajectory.clone().filter(|v| !v.is_null()),
            harness: raw.harness.clone(),
            model: raw.model.clone(),
            metadata: if raw.metadata.is_null() {
                json!({})
            } else {
                raw.metadata.clone()
            },
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let encoded = serde_json::to_vec(&rec)?;
        if encoded.len() > MAX_DATASET_ITEM_BYTES {
            return Err(StorageError::InvalidInput(format!(
                "dataset item exceeds maximum serialized size of {MAX_DATASET_ITEM_BYTES} bytes"
            )));
        }
        prepared.push((rec, encoded));
    }

    let mut created = Vec::with_capacity(prepared.len());
    for (rec, encoded) in prepared {
        ks_items.insert(dataset_item_key(dataset_id, &rec.item_id), &encoded)?;
        ks_versions.insert(
            dataset_item_version_key(dataset_id, &rec.item_id, next_ver),
            &encoded,
        )?;
        created.push(rec);
    }

    if !created.is_empty() {
        ds.current_version = next_ver;
        ds.item_count = ds.item_count.saturating_add(created.len());
        ds.updated_at = now_rfc3339();
        ks_datasets.insert(&ds.dataset_id, serde_json::to_vec(&ds)?)?;
    }
    Ok((ds, created, skipped_dupes))
}

pub fn update_dataset_item(
    ks_datasets: &Keyspace,
    ks_items: &Keyspace,
    ks_versions: &Keyspace,
    dataset_id: &str,
    item_id: &str,
    patch: &EvalDatasetItemUpdateInput,
) -> Result<EvalDatasetItem, StorageError> {
    let mut ds = get_dataset(ks_datasets, dataset_id)?;
    let key = dataset_item_key(dataset_id, item_id);
    let Some(bytes) = ks_items.get(&key)? else {
        return Err(StorageError::NotFound(format!(
            "dataset item '{item_id}' not found in '{dataset_id}'"
        )));
    };
    let mut rec: EvalDatasetItem = serde_json::from_slice(&bytes)?;
    if let Some(ref inp) = patch.input {
        let t = inp.trim();
        validate_dataset_item_field(Some(t), "input")?;
        validate_against_optional_schema(ds.input_schema.as_ref(), Some(t), "input")?;
        rec.input = t.to_string();
    }
    if let Some(ref chk) = patch.check {
        let t = chk.trim();
        validate_dataset_item_field(Some(t), "check")?;
        rec.check = if t.is_empty() { None } else { Some(t.to_string()) };
    }
    if let Some(ref exp) = patch.expected_output {
        let t = exp.trim();
        validate_dataset_item_field(Some(t), "expected_output")?;
        validate_against_optional_schema(
            ds.expected_output_schema.as_ref(),
            Some(t),
            "expected_output",
        )?;
        rec.expected_output = if t.is_empty() { None } else { Some(t.to_string()) };
    }
    if let Some(ref act) = patch.actual_output {
        let t = act.trim();
        validate_dataset_item_field(Some(t), "actual_output")?;
        rec.actual_output = if t.is_empty() { None } else { Some(t.to_string()) };
    }
    if let Some(ref ctx) = patch.reference_context {
        let t = ctx.trim();
        validate_dataset_item_field(Some(t), "reference_context")?;
        rec.reference_context = if t.is_empty() { None } else { Some(t.to_string()) };
    }
    if let Some(ref meta) = patch.metadata {
        rec.metadata = meta.clone();
    }

    let next_ver = ds.current_version.saturating_add(1);
    let now = now_rfc3339();
    rec.version = next_ver;
    rec.updated_at = now.clone();
    let encoded = serde_json::to_vec(&rec)?;
    if encoded.len() > MAX_DATASET_ITEM_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "dataset item exceeds maximum serialized size of {MAX_DATASET_ITEM_BYTES} bytes"
        )));
    }
    ks_items.insert(&key, &encoded)?;
    ks_versions.insert(
        dataset_item_version_key(dataset_id, item_id, next_ver),
        &encoded,
    )?;

    ds.current_version = next_ver;
    ds.updated_at = now;
    ks_datasets.insert(&ds.dataset_id, serde_json::to_vec(&ds)?)?;
    Ok(rec)
}

pub fn archive_dataset_item(
    ks_datasets: &Keyspace,
    ks_items: &Keyspace,
    ks_versions: &Keyspace,
    dataset_id: &str,
    item_id: &str,
    archived: bool,
) -> Result<EvalDatasetItem, StorageError> {
    let mut ds = get_dataset(ks_datasets, dataset_id)?;
    let key = dataset_item_key(dataset_id, item_id);
    let Some(bytes) = ks_items.get(&key)? else {
        return Err(StorageError::NotFound(format!(
            "dataset item '{item_id}' not found in '{dataset_id}'"
        )));
    };
    let mut rec: EvalDatasetItem = serde_json::from_slice(&bytes)?;
    let was_active = rec.status != "ARCHIVED";
    let next_ver = ds.current_version.saturating_add(1);
    let now = now_rfc3339();
    rec.status = if archived { "ARCHIVED" } else { "ACTIVE" }.to_string();
    rec.version = next_ver;
    rec.updated_at = now.clone();
    let encoded = serde_json::to_vec(&rec)?;
    ks_items.insert(&key, &encoded)?;
    ks_versions.insert(
        dataset_item_version_key(dataset_id, item_id, next_ver),
        &encoded,
    )?;

    if archived && was_active {
        ds.item_count = ds.item_count.saturating_sub(1);
    } else if !archived && !was_active {
        ds.item_count = ds.item_count.saturating_add(1);
    }
    ds.current_version = next_ver;
    ds.updated_at = now;
    ks_datasets.insert(&ds.dataset_id, serde_json::to_vec(&ds)?)?;
    Ok(rec)
}

pub fn delete_dataset_item(
    ks_datasets: &Keyspace,
    ks_items: &Keyspace,
    dataset_id: &str,
    item_id: &str,
) -> Result<bool, StorageError> {
    let mut ds = get_dataset(ks_datasets, dataset_id)?;
    let key = dataset_item_key(dataset_id, item_id);
    let Some(bytes) = ks_items.get(&key)? else {
        return Ok(false);
    };
    let was_active = serde_json::from_slice::<EvalDatasetItem>(&bytes)
        .map(|it| it.status != "ARCHIVED")
        .unwrap_or(true);
    ks_items.remove(&key)?;
    if was_active {
        ds.item_count = ds.item_count.saturating_sub(1);
    }
    ds.updated_at = now_rfc3339();
    ks_datasets.insert(&ds.dataset_id, serde_json::to_vec(&ds)?)?;
    Ok(true)
}

/// Lists dataset items either at the latest state or reconstructed at an exact pinned `version`
/// from the append-only `dataset_item_versions` log!
pub fn list_dataset_items_at_version(
    ks_datasets: &Keyspace,
    ks_items: &Keyspace,
    ks_versions: &Keyspace,
    dataset_id: &str,
    version: Option<u64>,
    include_archived: bool,
    offset: usize,
    limit: usize,
) -> Result<(Vec<EvalDatasetItem>, usize), StorageError> {
    let ds = get_dataset(ks_datasets, dataset_id)?;
    let mut all = all_items_for_version(&ds, ks_items, ks_versions, version, include_archived)?;
    all.sort_by(|a, b| a.item_id.cmp(&b.item_id));
    let total = all.len();
    let cap = limit.clamp(1, 10_000);
    let page = all.into_iter().skip(offset).take(cap).collect();
    Ok((page, total))
}

pub fn all_dataset_items_at_version(
    ks_datasets: &Keyspace,
    ks_items: &Keyspace,
    ks_versions: &Keyspace,
    dataset_id: &str,
    version: Option<u64>,
) -> Result<(EvalDataset, Vec<EvalDatasetItem>), StorageError> {
    let ds = get_dataset(ks_datasets, dataset_id)?;
    let mut all = all_items_for_version(&ds, ks_items, ks_versions, version, false)?;
    all.sort_by(|a, b| a.item_id.cmp(&b.item_id));
    Ok((ds, all))
}

fn all_items_for_version(
    ds: &EvalDataset,
    ks_items: &Keyspace,
    ks_versions: &Keyspace,
    version: Option<u64>,
    include_archived: bool,
) -> Result<Vec<EvalDatasetItem>, StorageError> {
    let prefix = format!("{}\0", ds.dataset_id);
    let mut rows = if let Some(target_ver) = version.filter(|v| *v > 0 && *v < ds.current_version) {
        let snapshots = decode_ks_prefix::<EvalDatasetItem>(ks_versions, &prefix)?;
        let mut latest_by_item: std::collections::BTreeMap<String, EvalDatasetItem> =
            std::collections::BTreeMap::new();
        for snap in snapshots {
            if snap.version <= target_ver {
                match latest_by_item.get(&snap.item_id) {
                    Some(cur) if cur.version >= snap.version => {}
                    _ => {
                        latest_by_item.insert(snap.item_id.clone(), snap);
                    }
                }
            }
        }
        if latest_by_item.is_empty() {
            // Backward compat for pre-versioning datasets
            decode_ks_prefix::<EvalDatasetItem>(ks_items, &prefix)?
        } else {
            latest_by_item.into_values().collect()
        }
    } else {
        decode_ks_prefix::<EvalDatasetItem>(ks_items, &prefix)?
    };
    if !include_archived {
        rows.retain(|it| it.status != "ARCHIVED");
    }
    Ok(rows)
}

pub fn delete_dataset(
    ks_datasets: &Keyspace,
    ks_items: &Keyspace,
    ks_versions: &Keyspace,
    dataset_id: &str,
) -> Result<bool, StorageError> {
    if ks_datasets.get(dataset_id)?.is_none() {
        return Ok(false);
    }
    let prefix = format!("{dataset_id}\0");
    for ks in [ks_items, ks_versions] {
        let keys: Vec<Vec<u8>> = ks
            .prefix(&prefix)
            .filter_map(|g| g.key().ok().map(|k| k.to_vec()))
            .collect();
        for k in keys {
            ks.remove(k)?;
        }
    }
    ks_datasets.remove(dataset_id)?;
    Ok(true)
}

pub fn save_eval_run(
    ks_runs: &Keyspace,
    run: &EvalRunRecord,
) -> Result<(), StorageError> {
    ks_runs.insert(&run.eval_run_id, serde_json::to_vec(run)?)?;
    Ok(())
}

pub fn get_eval_run(
    ks_runs: &Keyspace,
    eval_run_id: &str,
) -> Result<EvalRunRecord, StorageError> {
    let Some(bytes) = ks_runs.get(eval_run_id)? else {
        return Err(StorageError::NotFound(format!(
            "eval run '{eval_run_id}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_eval_runs(
    ks_runs: &Keyspace,
    dataset_id: Option<&str>,
    limit: usize,
) -> Result<Vec<EvalRunRecord>, StorageError> {
    let mut rows = decode_ks_all::<EvalRunRecord>(ks_runs)?;
    if let Some(ds) = dataset_id.filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.dataset_id == ds);
    }
    rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    rows.truncate(limit.clamp(1, 500));
    Ok(rows)
}

/// Called on daemon boot: marks any previously `"running"` eval runs as `"interrupted"`
/// so users can crash-resume them cleanly with `eval.run.resume`.
pub fn mark_interrupted_eval_runs(ks_runs: &Keyspace) -> Result<usize, StorageError> {
    let rows = decode_ks_all::<EvalRunRecord>(ks_runs)?;
    let mut marked = 0usize;
    let now = now_rfc3339();
    for mut run in rows {
        if run.status == "running" || run.status == "queued" {
            run.status = "interrupted".to_string();
            run.updated_at = now.clone();
            ks_runs.insert(&run.eval_run_id, serde_json::to_vec(&run)?)?;
            marked += 1;
        }
    }
    Ok(marked)
}

/// Returns already-completed `(item_id, evaluator_id)` pairs for crash-resuming a run.
pub fn completed_eval_result_keys(
    ks_results: &Keyspace,
    eval_run_id: &str,
) -> Result<std::collections::HashSet<(String, String)>, StorageError> {
    let prefix = format!("{eval_run_id}\0");
    let rows = decode_ks_prefix::<EvalResultRecord>(ks_results, &prefix)?;
    Ok(rows
        .into_iter()
        .filter(|r| r.decision != "error")
        .map(|r| (r.item_id, r.evaluator_id))
        .collect())
}

/// Persists a single `EvalResultRecord` and updates `EvalRunRecord` aggregate counters in **O(1)**
/// (checking only the single previous result key for idempotent upsert — zero O(N²) prefix scans!).
pub fn record_eval_result(
    ks_runs: &Keyspace,
    ks_results: &Keyspace,
    result: &EvalResultRecord,
) -> Result<EvalRunRecord, StorageError> {
    let key = eval_result_key(&result.eval_run_id, &result.item_id, &result.evaluator_id);
    let prev: Option<EvalResultRecord> = ks_results
        .get(&key)?
        .and_then(|b| serde_json::from_slice(&b).ok());
    ks_results.insert(&key, serde_json::to_vec(result)?)?;

    let mut run = get_eval_run(ks_runs, &result.eval_run_id)?;

    // Reverse previous contribution if this `(eval_run_id, item_id, evaluator_id)` is being updated
    if let Some(old) = prev {
        run.evaluated_items = run.evaluated_items.saturating_sub(1);
        match old.decision.as_str() {
            "pass" => {
                run.passed_items = run.passed_items.saturating_sub(1);
                run.scored_items = run.scored_items.saturating_sub(1);
                run.score_sum = (run.score_sum - old.score).max(0.0);
            }
            "fail" => {
                run.failed_items = run.failed_items.saturating_sub(1);
                run.scored_items = run.scored_items.saturating_sub(1);
                run.score_sum = (run.score_sum - old.score).max(0.0);
            }
            _ => {
                run.error_items = run.error_items.saturating_sub(1);
            }
        }
        if old.flagged {
            run.flagged_items = run.flagged_items.saturating_sub(1);
        }
        run.total_cost_usd = (run.total_cost_usd - old.cost_usd.unwrap_or(0.0)).max(0.0);
        run.total_latency_ms = run.total_latency_ms.saturating_sub(old.latency_ms.max(0));
    }

    // Apply new contribution in O(1)
    run.evaluated_items = run.evaluated_items.saturating_add(1);
    match result.decision.as_str() {
        "pass" => {
            run.passed_items = run.passed_items.saturating_add(1);
            run.scored_items = run.scored_items.saturating_add(1);
            run.score_sum += result.score;
        }
        "fail" => {
            run.failed_items = run.failed_items.saturating_add(1);
            run.scored_items = run.scored_items.saturating_add(1);
            run.score_sum += result.score;
        }
        _ => {
            run.error_items = run.error_items.saturating_add(1);
        }
    }
    if result.flagged {
        run.flagged_items = run.flagged_items.saturating_add(1);
    }
    run.total_cost_usd =
        ((run.total_cost_usd + result.cost_usd.unwrap_or(0.0)) * 1_000_000.0).round()
            / 1_000_000.0;
    run.total_latency_ms = run
        .total_latency_ms
        .saturating_add(result.latency_ms.max(0));

    let scored_count = run.scored_items.max(run.passed_items + run.failed_items);
    run.avg_score = if scored_count > 0 {
        ((run.score_sum / scored_count as f64) * 10_000.0).round() / 10_000.0
    } else {
        0.0
    };
    run.pass_rate = if scored_count > 0 {
        ((run.passed_items as f64 / scored_count as f64) * 10_000.0).round() / 10_000.0
    } else {
        0.0
    };

    if let Some(ref e) = result.error {
        run.last_error = Some(e.clone());
    }
    run.updated_at = now_rfc3339();
    ks_runs.insert(&run.eval_run_id, serde_json::to_vec(&run)?)?;
    Ok(run)
}

pub fn list_eval_results(
    ks_runs: &Keyspace,
    ks_results: &Keyspace,
    eval_run_id: &str,
    decision_filter: Option<&str>,
    offset: usize,
    limit: usize,
) -> Result<(Vec<EvalResultRecord>, usize), StorageError> {
    let _ = get_eval_run(ks_runs, eval_run_id)?;
    let prefix = format!("{eval_run_id}\0");
    let mut all = decode_ks_prefix::<EvalResultRecord>(ks_results, &prefix)?;
    if let Some(df) = decision_filter
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
    {
        let dfl = df.to_ascii_lowercase();
        all.retain(|r| r.decision == dfl);
    }
    all.sort_by(|a, b| a.item_id.cmp(&b.item_id).then(a.evaluator_id.cmp(&b.evaluator_id)));
    let total = all.len();
    let cap = limit.clamp(1, 5000);
    let page = all.into_iter().skip(offset).take(cap).collect();
    Ok((page, total))
}


// ── Live Online Trace Eval Targets & Flagged Data Storage (Langfuse-style) ──

/// A live online evaluation rule that runs automatically on incoming agent traces
/// matching its target filters, using an authenticated LLM-as-Judge decision model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalTarget {
    pub target_id: String,
    pub name: String,
    pub enabled: bool,
    /// `"all"` | `"harness"` | `"seat"` | `"query"`
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_filter: Option<String>,
    /// Required check criteria describing what the decision model checks for pass/fail.
    pub check_message: String,
    /// `"binary_pass_fail"` | `"score_0_1"` | `"multi_criteria"`
    pub decision_mode: String,
    pub pass_threshold: f64,
    /// Sampling rate `0.0..=1.0` (1.0 = evaluate every matching live trace).
    pub sampling_rate: f64,
    /// `"fail"` | `"below_threshold"` | `"pass"`
    pub flag_on: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<String>,
    pub evaluated_count: usize,
    pub passed_count: usize,
    pub flagged_count: usize,
    pub error_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_evaluated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_flagged_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvalTargetInput {
    #[serde(default)]
    pub target_id: Option<String>,
    pub name: String,
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub harness_filter: Option<String>,
    #[serde(default)]
    pub seat_filter: Option<String>,
    #[serde(default)]
    pub model_filter: Option<String>,
    #[serde(default)]
    pub query_filter: Option<String>,
    /// REQUIRED non-empty pass/fail check message.
    #[serde(default, alias = "check", alias = "rubric")]
    pub check_message: String,
    #[serde(default)]
    pub decision_mode: Option<String>,
    #[serde(default)]
    pub pass_threshold: Option<f64>,
    #[serde(default)]
    pub sampling_rate: Option<f64>,
    #[serde(default)]
    pub flag_on: Option<String>,
    #[serde(default)]
    pub judge_harness: Option<String>,
    #[serde(default)]
    pub judge_model: Option<String>,
}

fn default_true_bool() -> bool {
    true
}

/// Persisted snapshot of any flagged live trace or flagged dataset evaluation item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalFlagRecord {
    pub flag_id: String,
    /// `"live_trace"` | `"dataset_run"`
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub check_message: String,
    pub decision: String,
    pub score: f64,
    pub rationale: String,
    #[serde(default)]
    pub criteria_scores: Value,
    /// Full preserved snapshot of the flagged trace or dataset item (input, expected, actual, trace metadata).
    #[serde(default)]
    pub flagged_data: Value,
    pub judge_harness: String,
    pub judge_model: String,
    pub acknowledged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution_note: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
}

fn opt_trimmed(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .map(String::from)
}

pub fn upsert_eval_target(
    ks_targets: &Keyspace,
    input: &EvalTargetInput,
) -> Result<EvalTarget, StorageError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(StorageError::InvalidInput(
            "eval target name cannot be empty".into(),
        ));
    }
    let check_message = input.check_message.trim();
    if check_message.is_empty() {
        return Err(StorageError::InvalidInput(
            "check_message is required: specify what the decision model should check for pass/fail"
                .into(),
        ));
    }

    let existing = input
        .target_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|id| ks_targets.get(id).ok().flatten())
        .and_then(|bytes| serde_json::from_slice::<EvalTarget>(&bytes).ok());

    let now = now_rfc3339();
    let harness_filter = opt_trimmed(input.harness_filter.as_deref());
    let seat_filter = opt_trimmed(input.seat_filter.as_deref());
    let model_filter = opt_trimmed(input.model_filter.as_deref());
    let query_filter = opt_trimmed(input.query_filter.as_deref());

    let inferred_scope = if let Some(ref s) = input.scope
        && !s.trim().is_empty()
    {
        normalize_target_scope(s)
    } else if seat_filter.is_some() {
        "seat"
    } else if harness_filter.is_some() {
        "harness"
    } else if query_filter.is_some() || model_filter.is_some() {
        "query"
    } else {
        "all"
    };

    let target_id = existing
        .as_ref()
        .map(|e| e.target_id.clone())
        .or_else(|| {
            input
                .target_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
        .unwrap_or_else(|| format!("et_{}", Uuid::now_v7().simple()));

    let rec = EvalTarget {
        target_id: target_id.clone(),
        name: name.to_string(),
        enabled: input.enabled,
        scope: inferred_scope.to_string(),
        harness_filter,
        seat_filter,
        model_filter,
        query_filter,
        check_message: check_message.to_string(),
        decision_mode: normalize_decision_mode(
            input.decision_mode.as_deref().unwrap_or("binary_pass_fail"),
        )
        .to_string(),
        pass_threshold: input.pass_threshold.unwrap_or(0.7).clamp(0.0, 1.0),
        sampling_rate: input.sampling_rate.unwrap_or(1.0).clamp(0.0, 1.0),
        flag_on: normalize_flag_on(input.flag_on.as_deref().unwrap_or("fail")).to_string(),
        judge_harness: opt_trimmed(input.judge_harness.as_deref()),
        judge_model: opt_trimmed(input.judge_model.as_deref()),
        evaluated_count: existing.as_ref().map(|e| e.evaluated_count).unwrap_or(0),
        passed_count: existing.as_ref().map(|e| e.passed_count).unwrap_or(0),
        flagged_count: existing.as_ref().map(|e| e.flagged_count).unwrap_or(0),
        error_count: existing.as_ref().map(|e| e.error_count).unwrap_or(0),
        last_evaluated_at: existing.as_ref().and_then(|e| e.last_evaluated_at.clone()),
        last_flagged_at: existing.as_ref().and_then(|e| e.last_flagged_at.clone()),
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    ks_targets.insert(&rec.target_id, serde_json::to_vec(&rec)?)?;
    Ok(rec)
}

pub fn get_eval_target(ks_targets: &Keyspace, target_id: &str) -> Result<EvalTarget, StorageError> {
    let Some(bytes) = ks_targets.get(target_id)? else {
        return Err(StorageError::NotFound(format!(
            "eval target '{target_id}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_eval_targets(
    ks_targets: &Keyspace,
    enabled_only: bool,
) -> Result<Vec<EvalTarget>, StorageError> {
    let mut rows = decode_ks_all::<EvalTarget>(ks_targets)?;
    if enabled_only {
        rows.retain(|r| r.enabled);
    }
    rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(rows)
}

pub fn set_eval_target_enabled(
    ks_targets: &Keyspace,
    target_id: &str,
    enabled: bool,
) -> Result<EvalTarget, StorageError> {
    let mut rec = get_eval_target(ks_targets, target_id)?;
    if enabled && rec.check_message.trim().is_empty() {
        return Err(StorageError::InvalidInput(
            "cannot enable eval target with empty check_message".into(),
        ));
    }
    rec.enabled = enabled;
    rec.updated_at = now_rfc3339();
    ks_targets.insert(&rec.target_id, serde_json::to_vec(&rec)?)?;
    Ok(rec)
}

pub fn delete_eval_target(ks_targets: &Keyspace, target_id: &str) -> Result<bool, StorageError> {
    if ks_targets.get(target_id)?.is_none() {
        return Ok(false);
    }
    ks_targets.remove(target_id)?;
    Ok(true)
}

pub fn bump_eval_target_stats(
    ks_targets: &Keyspace,
    target_id: &str,
    passed: bool,
    flagged: bool,
    errored: bool,
) -> Result<EvalTarget, StorageError> {
    let mut rec = get_eval_target(ks_targets, target_id)?;
    let now = now_rfc3339();
    rec.evaluated_count = rec.evaluated_count.saturating_add(1);
    if passed {
        rec.passed_count = rec.passed_count.saturating_add(1);
    }
    if flagged {
        rec.flagged_count = rec.flagged_count.saturating_add(1);
        rec.last_flagged_at = Some(now.clone());
    }
    if errored {
        rec.error_count = rec.error_count.saturating_add(1);
    }
    rec.last_evaluated_at = Some(now.clone());
    rec.updated_at = now;
    ks_targets.insert(&rec.target_id, serde_json::to_vec(&rec)?)?;
    Ok(rec)
}

pub fn record_eval_flag(
    ks_flags: &Keyspace,
    flag: &EvalFlagRecord,
) -> Result<(), StorageError> {
    ks_flags.insert(&flag.flag_id, serde_json::to_vec(flag)?)?;
    Ok(())
}

pub fn get_eval_flag(ks_flags: &Keyspace, flag_id: &str) -> Result<EvalFlagRecord, StorageError> {
    let Some(bytes) = ks_flags.get(flag_id)? else {
        return Err(StorageError::NotFound(format!(
            "eval flag '{flag_id}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_eval_flags(
    ks_flags: &Keyspace,
    source: Option<&str>,
    target_id: Option<&str>,
    eval_run_id: Option<&str>,
    acknowledged: Option<bool>,
    offset: usize,
    limit: usize,
) -> Result<(Vec<EvalFlagRecord>, usize), StorageError> {
    let mut rows = decode_ks_all::<EvalFlagRecord>(ks_flags)?;
    if let Some(src) = source
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
    {
        rows.retain(|r| r.source.eq_ignore_ascii_case(src));
    }
    if let Some(tid) = target_id.map(str::trim).filter(|s| !s.is_empty()) {
        rows.retain(|r| r.target_id.as_deref() == Some(tid));
    }
    if let Some(rid) = eval_run_id.map(str::trim).filter(|s| !s.is_empty()) {
        rows.retain(|r| r.eval_run_id.as_deref() == Some(rid));
    }
    if let Some(ack) = acknowledged {
        rows.retain(|r| r.acknowledged == ack);
    }
    rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let total = rows.len();
    let cap = limit.clamp(1, 5000);
    let page = rows.into_iter().skip(offset).take(cap).collect();
    Ok((page, total))
}

pub fn count_unacknowledged_flags(ks_flags: &Keyspace) -> usize {
    decode_ks_all::<EvalFlagRecord>(ks_flags)
        .map(|rows| rows.into_iter().filter(|r| !r.acknowledged).count())
        .unwrap_or(0)
}

pub fn resolve_eval_flag(
    ks_flags: &Keyspace,
    flag_id: &str,
    acknowledged: bool,
    resolution_note: Option<&str>,
) -> Result<EvalFlagRecord, StorageError> {
    let mut rec = get_eval_flag(ks_flags, flag_id)?;
    rec.acknowledged = acknowledged;
    rec.resolution_note = resolution_note
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    rec.resolved_at = if acknowledged {
        Some(now_rfc3339())
    } else {
        None
    };
    ks_flags.insert(&rec.flag_id, serde_json::to_vec(&rec)?)?;
    Ok(rec)
}

pub fn delete_eval_flag(ks_flags: &Keyspace, flag_id: &str) -> Result<bool, StorageError> {
    if ks_flags.get(flag_id)?.is_none() {
        return Ok(false);
    }
    ks_flags.remove(flag_id)?;
    Ok(true)
}

/// Langfuse Annotation Queue → Regression Dataset loop: promotes flagged traces/items
/// into a stored `EvalDataset` preserving each item's input, output, expected output, and check!
pub fn export_flags_to_dataset(
    ks_flags: &Keyspace,
    ks_datasets: &Keyspace,
    ks_items: &Keyspace,
    ks_versions: &Keyspace,
    default_machine_id: &str,
    flag_ids: Option<&[String]>,
    target_id: Option<&str>,
    eval_run_id: Option<&str>,
    dataset_id: Option<&str>,
    dataset_name: Option<&str>,
) -> Result<(EvalDataset, usize), StorageError> {
    let flags: Vec<EvalFlagRecord> = if let Some(ids) = flag_ids
        && !ids.is_empty()
    {
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Ok(f) = get_eval_flag(ks_flags, id) {
                out.push(f);
            }
        }
        out
    } else {
        let (rows, _) = list_eval_flags(ks_flags, None, target_id, eval_run_id, None, 0, 5000)?;
        rows
    };

    if flags.is_empty() {
        return Err(StorageError::InvalidInput(
            "no matching eval flags found to export into dataset".into(),
        ));
    }

    let items: Vec<EvalDatasetItemInput> = flags
        .iter()
        .map(|f| {
            let input = f.flagged_data["input"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_string();
            let actual = f.flagged_data["actual_output"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let expected = f.flagged_data["expected_output"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let ref_ctx = f.flagged_data["reference_context"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            EvalDatasetItemInput {
                input: if input.is_empty() {
                    format!("[flagged:{}]", f.flag_id)
                } else {
                    input
                },
                check: Some(f.check_message.clone()),
                expected_output: expected,
                actual_output: actual,
                reference_context: ref_ctx,
                origin_machine_id: f.flagged_data["origin_machine_id"]
                    .as_str()
                    .map(String::from),
                trace_id: f.trace_id.clone(),
                span_id: f.span_id.clone(),
                trajectory: f.flagged_data.get("trajectory").cloned().filter(|v| !v.is_null()),
                harness: f.harness.clone(),
                model: f.model.clone(),
                metadata: json!({
                    "exported_from_flag_id": f.flag_id,
                    "original_source": f.source,
                    "original_decision": f.decision,
                    "original_score": f.score,
                    "original_rationale": f.rationale,
                    "target_id": f.target_id,
                    "eval_run_id": f.eval_run_id,
                    "seat_id": f.seat_id,
                }),
            }
        })
        .collect();

    let target_ds_id = if let Some(dsid) = dataset_id.map(str::trim).filter(|s| !s.is_empty()) {
        let _ = get_dataset(ks_datasets, dsid)?;
        dsid.to_string()
    } else {
        let ds_name = dataset_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                format!(
                    "Flagged Regression {}",
                    UtcDateTime::now().to_rfc3339().get(..16).unwrap_or("set")
                )
            });
        let ds = create_dataset(
            ks_datasets,
            &EvalDatasetCreateInput {
                name: ds_name,
                description: "Exported from flagged live traces / eval runs".to_string(),
                source: Some("flags".to_string()),
                tags: vec!["flagged".to_string(), "regression".to_string()],
                ..Default::default()
            },
        )?;
        ds.dataset_id
    };

    let (ds, created, _dupes) = add_dataset_items_versioned(
        ks_datasets,
        ks_items,
        ks_versions,
        &target_ds_id,
        &items,
        true,
        default_machine_id,
    )?;
    Ok((ds, created.len()))
}
