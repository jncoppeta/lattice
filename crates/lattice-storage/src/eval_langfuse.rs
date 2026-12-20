use std::collections::BTreeMap;

use fjall::Keyspace;
use lattice_core::utc::UtcDateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{StorageError, decode_ks_all, decode_ks_prefix};

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

pub const SCORE_DATA_TYPES: &[&str] = &["NUMERIC", "CATEGORICAL", "BOOLEAN", "TEXT"];
pub const SCORE_SOURCES: &[&str] = &["API", "EVAL", "ANNOTATION"];
pub const EVAL_TEMPLATE_KINDS: &[&str] = &[
    "llm_judge",
    "deterministic",
    "trajectory",
    "budget",
    "sandbox",
];

pub fn normalize_score_data_type(raw: &str) -> &'static str {
    match raw.trim().to_ascii_uppercase().as_str() {
        "CATEGORICAL" | "CATEGORY" | "ENUM" => "CATEGORICAL",
        "BOOLEAN" | "BOOL" | "BINARY" => "BOOLEAN",
        "TEXT" | "STRING" => "TEXT",
        _ => "NUMERIC",
    }
}

pub fn normalize_score_source(raw: &str) -> &'static str {
    match raw.trim().to_ascii_uppercase().as_str() {
        "API" => "API",
        "ANNOTATION" | "HUMAN" => "ANNOTATION",
        _ => "EVAL",
    }
}

pub fn normalize_template_kind(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "deterministic" | "rule" => "deterministic",
        "trajectory" | "tool" | "agent_trajectory" => "trajectory",
        "budget" | "cost" | "latency" => "budget",
        "sandbox" | "verifier" | "command" => "sandbox",
        _ => "llm_judge",
    }
}

// ── 1. First-Class ScoreConfig & Score Primitives (with Secondary Prefix Indexes) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreCategory {
    pub label: String,
    pub value: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreConfig {
    pub config_id: String,
    pub name: String,
    /// `"NUMERIC"` | `"CATEGORICAL"` | `"BOOLEAN"` | `"TEXT"`
    pub data_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_value: Option<f64>,
    #[serde(default)]
    pub categories: Vec<ScoreCategory>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub is_archived: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScoreConfigInput {
    #[serde(default)]
    pub config_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub data_type: Option<String>,
    #[serde(default)]
    pub min_value: Option<f64>,
    #[serde(default)]
    pub max_value: Option<f64>,
    #[serde(default)]
    pub categories: Vec<ScoreCategory>,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreRecord {
    /// Idempotent score identifier (`sc_<uuidv7>` or caller-provided idempotency key).
    pub score_id: String,
    pub origin_machine_id: String,
    /// Single-parent target linking (at least one of trace_id / span_id / session_id / dataset_run_id / dataset_run_item_id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset_run_item_id: Option<String>,
    pub name: String,
    /// `"NUMERIC"` | `"CATEGORICAL"` | `"BOOLEAN"` | `"TEXT"`
    pub data_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub string_value: Option<String>,
    /// `"API"` | `"EVAL"` | `"ANNOTATION"`
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluator_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default)]
    pub metadata: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScoreUpsertInput {
    #[serde(default)]
    pub score_id: Option<String>,
    #[serde(default)]
    pub origin_machine_id: Option<String>,
    #[serde(default)]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub span_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub dataset_run_id: Option<String>,
    #[serde(default)]
    pub dataset_run_item_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub data_type: Option<String>,
    #[serde(default)]
    pub value: Option<f64>,
    #[serde(default)]
    pub string_value: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub config_id: Option<String>,
    #[serde(default)]
    pub evaluator_id: Option<String>,
    #[serde(default)]
    pub job_execution_id: Option<String>,
    #[serde(default)]
    pub author_device_id: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub metadata: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScoreFilter {
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
    pub session_id: Option<String>,
    pub dataset_run_id: Option<String>,
    pub dataset_run_item_id: Option<String>,
    pub machine_id: Option<String>,
    pub name: Option<String>,
    pub source: Option<String>,
    pub config_id: Option<String>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreStatsEntry {
    pub name: String,
    pub data_type: String,
    pub count: usize,
    pub mean: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub stddev: Option<f64>,
    pub category_counts: BTreeMap<String, usize>,
}

fn opt_clean(v: Option<&str>) -> Option<String> {
    v.map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

fn score_trace_idx_key(trace_id: &str, score_id: &str) -> String {
    format!("{trace_id}\0{score_id}")
}

fn score_run_idx_key(run_id: &str, score_id: &str) -> String {
    format!("{run_id}\0{score_id}")
}

pub fn create_score_config(
    ks_configs: &Keyspace,
    input: &ScoreConfigInput,
) -> Result<ScoreConfig, StorageError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(StorageError::InvalidInput(
            "score config name cannot be empty".into(),
        ));
    }
    let data_type = normalize_score_data_type(input.data_type.as_deref().unwrap_or("NUMERIC"));
    if let (Some(lo), Some(hi)) = (input.min_value, input.max_value)
        && lo > hi
    {
        return Err(StorageError::InvalidInput(format!(
            "score config min_value ({lo}) cannot exceed max_value ({hi})"
        )));
    }
    if data_type == "CATEGORICAL" && input.categories.is_empty() {
        return Err(StorageError::InvalidInput(
            "CATEGORICAL score config requires at least one category".into(),
        ));
    }
    let now = now_rfc3339();
    let config_id = opt_clean(input.config_id.as_deref())
        .unwrap_or_else(|| format!("scc_{}", Uuid::now_v7().simple()));
    let existing = ks_configs
        .get(&config_id)?
        .and_then(|b| serde_json::from_slice::<ScoreConfig>(&b).ok());

    let rec = ScoreConfig {
        config_id: config_id.clone(),
        name: name.to_string(),
        data_type: data_type.to_string(),
        min_value: if data_type == "BOOLEAN" {
            Some(0.0)
        } else {
            input.min_value
        },
        max_value: if data_type == "BOOLEAN" {
            Some(1.0)
        } else {
            input.max_value
        },
        categories: if data_type == "BOOLEAN" && input.categories.is_empty() {
            vec![
                ScoreCategory {
                    label: "False".to_string(),
                    value: 0.0,
                },
                ScoreCategory {
                    label: "True".to_string(),
                    value: 1.0,
                },
            ]
        } else {
            input.categories.clone()
        },
        description: input.description.trim().to_string(),
        is_archived: existing.as_ref().map(|e| e.is_archived).unwrap_or(false),
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    ks_configs.insert(&rec.config_id, serde_json::to_vec(&rec)?)?;
    Ok(rec)
}

pub fn list_score_configs(
    ks_configs: &Keyspace,
    include_archived: bool,
) -> Result<Vec<ScoreConfig>, StorageError> {
    let mut rows = decode_ks_all::<ScoreConfig>(ks_configs)?;
    if !include_archived {
        rows.retain(|r| !r.is_archived);
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

pub fn archive_score_config(
    ks_configs: &Keyspace,
    config_id: &str,
    archived: bool,
) -> Result<ScoreConfig, StorageError> {
    let Some(bytes) = ks_configs.get(config_id)? else {
        return Err(StorageError::NotFound(format!(
            "score config '{config_id}' not found"
        )));
    };
    let mut rec: ScoreConfig = serde_json::from_slice(&bytes)?;
    rec.is_archived = archived;
    rec.updated_at = now_rfc3339();
    ks_configs.insert(&rec.config_id, serde_json::to_vec(&rec)?)?;
    Ok(rec)
}

pub fn upsert_score(
    ks_scores: &Keyspace,
    ks_scores_by_trace: &Keyspace,
    ks_scores_by_run: &Keyspace,
    ks_configs: &Keyspace,
    default_machine_id: &str,
    input: &ScoreUpsertInput,
) -> Result<ScoreRecord, StorageError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(StorageError::InvalidInput(
            "score name cannot be empty".into(),
        ));
    }

    let trace_id = opt_clean(input.trace_id.as_deref());
    let span_id = opt_clean(input.span_id.as_deref());
    let session_id = opt_clean(input.session_id.as_deref());
    let dataset_run_id = opt_clean(input.dataset_run_id.as_deref());
    let dataset_run_item_id = opt_clean(input.dataset_run_item_id.as_deref());

    if trace_id.is_none()
        && span_id.is_none()
        && session_id.is_none()
        && dataset_run_id.is_none()
        && dataset_run_item_id.is_none()
    {
        return Err(StorageError::InvalidInput(
            "score must link to at least one parent (trace_id, span_id, session_id, dataset_run_id, or dataset_run_item_id)".into(),
        ));
    }

    let config_id = opt_clean(input.config_id.as_deref());
    let cfg = if let Some(ref cid) = config_id {
        let Some(bytes) = ks_configs.get(cid)? else {
            return Err(StorageError::NotFound(format!(
                "score config '{cid}' not found"
            )));
        };
        Some(serde_json::from_slice::<ScoreConfig>(&bytes)?)
    } else {
        None
    };

    let data_type = cfg
        .as_ref()
        .map(|c| c.data_type.as_str())
        .unwrap_or_else(|| normalize_score_data_type(input.data_type.as_deref().unwrap_or("NUMERIC")));

    let mut value = input.value;
    let mut string_value = opt_clean(input.string_value.as_deref());

    // Enforce ScoreConfig schema rules
    match data_type {
        "NUMERIC" => {
            let v = value.ok_or_else(|| {
                StorageError::InvalidInput("NUMERIC score requires numeric 'value'".into())
            })?;
            if let Some(ref c) = cfg {
                if let Some(lo) = c.min_value
                    && v < lo
                {
                    return Err(StorageError::InvalidInput(format!(
                        "score value {v} is below config '{}' min_value {lo}",
                        c.name
                    )));
                }
                if let Some(hi) = c.max_value
                    && v > hi
                {
                    return Err(StorageError::InvalidInput(format!(
                        "score value {v} exceeds config '{}' max_value {hi}",
                        c.name
                    )));
                }
            }
        }
        "BOOLEAN" => {
            let bval = if let Some(v) = value {
                if (v - 0.0).abs() < 1e-9 || (v - 1.0).abs() < 1e-9 {
                    v.round()
                } else {
                    return Err(StorageError::InvalidInput(
                        "BOOLEAN score 'value' must be 0 or 1".into(),
                    ));
                }
            } else if let Some(ref s) = string_value {
                match s.to_ascii_lowercase().as_str() {
                    "true" | "yes" | "pass" | "1" => 1.0,
                    "false" | "no" | "fail" | "0" => 0.0,
                    _ => {
                        return Err(StorageError::InvalidInput(format!(
                            "invalid BOOLEAN string_value '{s}'"
                        )));
                    }
                }
            } else {
                return Err(StorageError::InvalidInput(
                    "BOOLEAN score requires value (0|1) or string_value".into(),
                ));
            };
            value = Some(bval);
            if string_value.is_none() {
                string_value = Some(if bval >= 0.5 { "True" } else { "False" }.to_string());
            }
        }
        "CATEGORICAL" => {
            if let Some(ref c) = cfg {
                if let Some(ref lbl) = string_value {
                    if let Some(cat) = c
                        .categories
                        .iter()
                        .find(|ct| ct.label.eq_ignore_ascii_case(lbl))
                    {
                        string_value = Some(cat.label.clone());
                        value = Some(cat.value);
                    } else {
                        return Err(StorageError::InvalidInput(format!(
                            "category '{lbl}' not allowed by score config '{}'",
                            c.name
                        )));
                    }
                } else if let Some(v) = value {
                    if let Some(cat) = c
                        .categories
                        .iter()
                        .find(|ct| (ct.value - v).abs() < 1e-9)
                    {
                        string_value = Some(cat.label.clone());
                    } else {
                        return Err(StorageError::InvalidInput(format!(
                            "numeric category value {v} not allowed by score config '{}'",
                            c.name
                        )));
                    }
                } else {
                    return Err(StorageError::InvalidInput(
                        "CATEGORICAL score requires string_value or value".into(),
                    ));
                }
            } else if string_value.is_none() && value.is_none() {
                return Err(StorageError::InvalidInput(
                    "CATEGORICAL score requires string_value".into(),
                ));
            }
        }
        "TEXT" => {
            if string_value.is_none() {
                return Err(StorageError::InvalidInput(
                    "TEXT score requires non-empty string_value".into(),
                ));
            }
        }
        _ => {}
    }

    let now = now_rfc3339();
    let score_id = opt_clean(input.score_id.as_deref())
        .unwrap_or_else(|| format!("sc_{}", Uuid::now_v7().simple()));
    let existing = ks_scores
        .get(&score_id)?
        .and_then(|b| serde_json::from_slice::<ScoreRecord>(&b).ok());

    // Clean old index entries if parent changed on idempotent upsert
    if let Some(ref prev) = existing {
        if let Some(ref old_tid) = prev.trace_id
            && prev.trace_id != trace_id
        {
            let _ = ks_scores_by_trace.remove(score_trace_idx_key(old_tid, &score_id));
        }
        if let Some(ref old_rid) = prev.dataset_run_id
            && prev.dataset_run_id != dataset_run_id
        {
            let _ = ks_scores_by_run.remove(score_run_idx_key(old_rid, &score_id));
        }
    }

    let rec = ScoreRecord {
        score_id: score_id.clone(),
        origin_machine_id: opt_clean(input.origin_machine_id.as_deref())
            .unwrap_or_else(|| default_machine_id.to_string()),
        trace_id: trace_id.clone(),
        span_id,
        session_id,
        dataset_run_id: dataset_run_id.clone(),
        dataset_run_item_id,
        name: name.to_string(),
        data_type: data_type.to_string(),
        value,
        string_value,
        source: normalize_score_source(input.source.as_deref().unwrap_or("EVAL")).to_string(),
        config_id,
        evaluator_id: opt_clean(input.evaluator_id.as_deref()),
        job_execution_id: opt_clean(input.job_execution_id.as_deref()),
        author_device_id: opt_clean(input.author_device_id.as_deref()),
        comment: opt_clean(input.comment.as_deref()),
        metadata: if input.metadata.is_null() {
            json!({})
        } else {
            input.metadata.clone()
        },
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };

    let encoded = serde_json::to_vec(&rec)?;
    ks_scores.insert(&rec.score_id, &encoded)?;
    if let Some(ref tid) = trace_id {
        ks_scores_by_trace.insert(score_trace_idx_key(tid, &rec.score_id), rec.score_id.as_bytes())?;
    }
    if let Some(ref rid) = dataset_run_id {
        ks_scores_by_run.insert(score_run_idx_key(rid, &rec.score_id), rec.score_id.as_bytes())?;
    }
    Ok(rec)
}

pub fn delete_score(
    ks_scores: &Keyspace,
    ks_scores_by_trace: &Keyspace,
    ks_scores_by_run: &Keyspace,
    score_id: &str,
) -> Result<bool, StorageError> {
    let Some(bytes) = ks_scores.get(score_id)? else {
        return Ok(false);
    };
    if let Ok(rec) = serde_json::from_slice::<ScoreRecord>(&bytes) {
        if let Some(ref tid) = rec.trace_id {
            let _ = ks_scores_by_trace.remove(score_trace_idx_key(tid, &rec.score_id));
        }
        if let Some(ref rid) = rec.dataset_run_id {
            let _ = ks_scores_by_run.remove(score_run_idx_key(rid, &rec.score_id));
        }
    }
    ks_scores.remove(score_id)?;
    Ok(true)
}

fn fetch_scores_by_index(
    ks_scores: &Keyspace,
    ks_index: &Keyspace,
    prefix: &str,
) -> Result<Vec<ScoreRecord>, StorageError> {
    let mut out = Vec::new();
    for guard in ks_index.prefix(prefix) {
        let id_bytes = guard.value()?;
        if let Ok(sid) = std::str::from_utf8(&id_bytes)
            && let Some(raw) = ks_scores.get(sid)?
            && let Ok(rec) = serde_json::from_slice::<ScoreRecord>(&raw)
        {
            out.push(rec);
        }
    }
    Ok(out)
}

pub fn list_scores(
    ks_scores: &Keyspace,
    ks_scores_by_trace: &Keyspace,
    ks_scores_by_run: &Keyspace,
    filter: &ScoreFilter,
) -> Result<(Vec<ScoreRecord>, usize), StorageError> {
    // Use O(K) secondary prefix indexes whenever trace_id or dataset_run_id is provided!
    let mut rows = if let Some(ref tid) = filter.trace_id.as_deref().filter(|s| !s.trim().is_empty()) {
        fetch_scores_by_index(ks_scores, ks_scores_by_trace, &format!("{tid}\0"))?
    } else if let Some(ref rid) = filter.dataset_run_id.as_deref().filter(|s| !s.trim().is_empty()) {
        fetch_scores_by_index(ks_scores, ks_scores_by_run, &format!("{rid}\0"))?
    } else {
        decode_ks_all::<ScoreRecord>(ks_scores)?
    };

    if let Some(ref tid) = filter.trace_id.as_deref().filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.trace_id.as_deref() == Some(*tid));
    }
    if let Some(ref sid) = filter.span_id.as_deref().filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.span_id.as_deref() == Some(*sid));
    }
    if let Some(ref sess) = filter.session_id.as_deref().filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.session_id.as_deref() == Some(*sess));
    }
    if let Some(ref rid) = filter.dataset_run_id.as_deref().filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.dataset_run_id.as_deref() == Some(*rid));
    }
    if let Some(ref riid) = filter.dataset_run_item_id.as_deref().filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.dataset_run_item_id.as_deref() == Some(*riid));
    }
    if let Some(ref mid) = filter.machine_id.as_deref().filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.origin_machine_id.eq_ignore_ascii_case(mid));
    }
    if let Some(ref nm) = filter.name.as_deref().filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.name.eq_ignore_ascii_case(nm));
    }
    if let Some(ref src) = filter.source.as_deref().filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.source.eq_ignore_ascii_case(src));
    }
    if let Some(ref cid) = filter.config_id.as_deref().filter(|s| !s.trim().is_empty()) {
        rows.retain(|r| r.config_id.as_deref() == Some(*cid));
    }

    rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let total = rows.len();
    let cap = if filter.limit == 0 {
        200
    } else {
        filter.limit.clamp(1, 5000)
    };
    let page = rows.into_iter().skip(filter.offset).take(cap).collect();
    Ok((page, total))
}

pub fn percentile_sorted(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    Some(sorted[idx.min(sorted.len() - 1)])
}

pub fn compute_score_stats(
    ks_scores: &Keyspace,
    ks_scores_by_trace: &Keyspace,
    ks_scores_by_run: &Keyspace,
    filter: &ScoreFilter,
) -> Result<Vec<ScoreStatsEntry>, StorageError> {
    let mut f = filter.clone();
    f.offset = 0;
    f.limit = 5000;
    let (rows, _) = list_scores(ks_scores, ks_scores_by_trace, ks_scores_by_run, &f)?;

    let mut groups: BTreeMap<(String, String), Vec<ScoreRecord>> = BTreeMap::new();
    for r in rows {
        groups
            .entry((r.name.clone(), r.data_type.clone()))
            .or_default()
            .push(r);
    }

    let mut stats = Vec::with_capacity(groups.len());
    for ((name, data_type), recs) in groups {
        let mut nums: Vec<f64> = recs.iter().filter_map(|r| r.value).collect();
        nums.sort_by(|a, b| a.total_cmp(b));
        let mut cat_counts: BTreeMap<String, usize> = BTreeMap::new();
        for r in &recs {
            if let Some(ref s) = r.string_value {
                *cat_counts.entry(s.clone()).or_insert(0) += 1;
            }
        }
        let (mean, min, max, p50, p95, stddev) = if !nums.is_empty() {
            let n = nums.len() as f64;
            let mean = nums.iter().sum::<f64>() / n;
            let var = nums.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
            (
                Some((mean * 10_000.0).round() / 10_000.0),
                nums.first().copied(),
                nums.last().copied(),
                percentile_sorted(&nums, 0.50),
                percentile_sorted(&nums, 0.95),
                Some((var.sqrt() * 10_000.0).round() / 10_000.0),
            )
        } else {
            (None, None, None, None, None, None)
        };
        stats.push(ScoreStatsEntry {
            name,
            data_type,
            count: recs.len(),
            mean,
            min,
            max,
            p50,
            p95,
            stddev,
            category_counts: cat_counts,
        });
    }
    Ok(stats)
}

// ── 2. Reusable Versioned EvalTemplates ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalTemplate {
    pub template_id: String,
    pub name: String,
    pub version: u32,
    /// `"llm_judge"` | `"deterministic"` | `"trajectory"` | `"budget"` | `"sandbox"`
    pub kind: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub vars: Vec<String>,
    /// Mapping from template variable names -> dotted extraction path (e.g. `trace.input`, `trace.output`, `trace.trajectory`, `dataset_item.expected_output`).
    #[serde(default)]
    pub variable_mapping: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_config_id: Option<String>,
    /// Kind-specific config (e.g. deterministic rule, trajectory tool constraints, budget limits, sandbox command).
    #[serde(default)]
    pub config: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvalTemplateInput {
    pub name: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub vars: Vec<String>,
    #[serde(default)]
    pub variable_mapping: Value,
    #[serde(default)]
    pub output_schema: Option<Value>,
    #[serde(default)]
    pub score_config_id: Option<String>,
    #[serde(default)]
    pub config: Value,
}

pub fn create_eval_template(
    ks_templates: &Keyspace,
    input: &EvalTemplateInput,
) -> Result<EvalTemplate, StorageError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(StorageError::InvalidInput(
            "eval template name cannot be empty".into(),
        ));
    }
    let kind = normalize_template_kind(input.kind.as_deref().unwrap_or("llm_judge"));
    if kind == "llm_judge" && input.prompt.trim().is_empty() {
        return Err(StorageError::InvalidInput(
            "llm_judge eval template requires a non-empty prompt/check_message".into(),
        ));
    }
    // Auto-increment version for templates sharing the same name (immutable versioning)
    let all = decode_ks_all::<EvalTemplate>(ks_templates)?;
    let next_ver = all
        .iter()
        .filter(|t| t.name.eq_ignore_ascii_case(name))
        .map(|t| t.version)
        .max()
        .unwrap_or(0)
        + 1;

    let rec = EvalTemplate {
        template_id: format!("etpl_{}", Uuid::now_v7().simple()),
        name: name.to_string(),
        version: next_ver,
        kind: kind.to_string(),
        prompt: input.prompt.trim().to_string(),
        vars: input.vars.clone(),
        variable_mapping: if input.variable_mapping.is_null() {
            json!({
                "input": "trace.input",
                "output": "trace.output",
                "trajectory": "trace.trajectory",
                "expected_output": "dataset_item.expected_output"
            })
        } else {
            input.variable_mapping.clone()
        },
        output_schema: input.output_schema.clone(),
        score_config_id: opt_clean(input.score_config_id.as_deref()),
        config: if input.config.is_null() {
            json!({})
        } else {
            input.config.clone()
        },
        created_at: now_rfc3339(),
    };
    ks_templates.insert(&rec.template_id, serde_json::to_vec(&rec)?)?;
    Ok(rec)
}

pub fn get_eval_template(
    ks_templates: &Keyspace,
    template_id: &str,
) -> Result<EvalTemplate, StorageError> {
    let Some(bytes) = ks_templates.get(template_id)? else {
        return Err(StorageError::NotFound(format!(
            "eval template '{template_id}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_eval_templates(
    ks_templates: &Keyspace,
    name_filter: Option<&str>,
    kind_filter: Option<&str>,
) -> Result<Vec<EvalTemplate>, StorageError> {
    let mut rows = decode_ks_all::<EvalTemplate>(ks_templates)?;
    if let Some(n) = name_filter.map(str::trim).filter(|s| !s.is_empty()) {
        let nl = n.to_ascii_lowercase();
        rows.retain(|r| r.name.to_ascii_lowercase().contains(&nl));
    }
    if let Some(k) = kind_filter.map(str::trim).filter(|s| !s.is_empty()) {
        rows.retain(|r| r.kind.eq_ignore_ascii_case(k));
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name).then(b.version.cmp(&a.version)));
    Ok(rows)
}

// ── 3. Online/Offline JobConfigurations & JobExecutions ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalJobConfig {
    pub job_id: String,
    pub name: String,
    /// `"trace"` | `"observation"` | `"dataset_run_item"`
    pub target_object: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
    /// Required unless `template_id` references a valid template.
    pub check_message: String,
    /// Filter JSON: `{ harness, machine_id, seat_id, kind, status, min_latency_ms, model, query, tag }`
    #[serde(default)]
    pub filter: Value,
    /// Deterministic sampling `0.0..=1.0`.
    pub sampling: f64,
    /// Delay in ms to wait for trace completion / child spans before judging.
    pub delay_ms: u64,
    /// `"ACTIVE"` | `"INACTIVE"`
    pub status: String,
    pub pass_threshold: f64,
    pub flag_on: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_config_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_id_on_flag: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvalJobConfigInput {
    #[serde(default)]
    pub job_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub target_object: Option<String>,
    #[serde(default)]
    pub template_id: Option<String>,
    #[serde(default, alias = "check", alias = "rubric")]
    pub check_message: String,
    #[serde(default)]
    pub filter: Value,
    #[serde(default)]
    pub sampling: Option<f64>,
    #[serde(default)]
    pub delay_ms: Option<u64>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub pass_threshold: Option<f64>,
    #[serde(default)]
    pub flag_on: Option<String>,
    #[serde(default)]
    pub judge_harness: Option<String>,
    #[serde(default)]
    pub judge_model: Option<String>,
    #[serde(default)]
    pub score_config_id: Option<String>,
    #[serde(default)]
    pub queue_id_on_flag: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalJobExecution {
    pub execution_id: String,
    pub job_id: String,
    pub target_object: String,
    pub origin_machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset_run_item_id: Option<String>,
    /// `"PENDING"` | `"DELAYED"` | `"RUNNING"` | `"COMPLETED"` | `"ERROR"`
    pub status: String,
    pub retry_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

fn job_exec_key(job_id: &str, execution_id: &str) -> String {
    format!("{job_id}\0{execution_id}")
}

pub fn upsert_eval_job(
    ks_jobs: &Keyspace,
    ks_templates: &Keyspace,
    input: &EvalJobConfigInput,
) -> Result<EvalJobConfig, StorageError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(StorageError::InvalidInput(
            "eval job name cannot be empty".into(),
        ));
    }
    let template_id = opt_clean(input.template_id.as_deref());
    let mut check_message = input.check_message.trim().to_string();
    if let Some(ref tid) = template_id {
        let tpl = get_eval_template(ks_templates, tid)?;
        if check_message.is_empty() {
            check_message = if !tpl.prompt.is_empty() {
                tpl.prompt
            } else {
                format!("template:{}:v{}", tpl.name, tpl.version)
            };
        }
    }
    if check_message.is_empty() {
        return Err(StorageError::InvalidInput(
            "eval job requires check_message or a valid template_id".into(),
        ));
    }

    let target_object = match input
        .target_object
        .as_deref()
        .unwrap_or("trace")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "observation" | "span" => "observation",
        "dataset_run_item" | "dataset" => "dataset_run_item",
        _ => "trace",
    };
    let status = match input
        .status
        .as_deref()
        .unwrap_or("ACTIVE")
        .trim()
        .to_ascii_uppercase()
        .as_str()
    {
        "INACTIVE" | "PAUSED" | "DISABLED" => "INACTIVE",
        _ => "ACTIVE",
    };

    let now = now_rfc3339();
    let job_id = opt_clean(input.job_id.as_deref())
        .unwrap_or_else(|| format!("ejob_{}", Uuid::now_v7().simple()));
    let existing = ks_jobs
        .get(&job_id)?
        .and_then(|b| serde_json::from_slice::<EvalJobConfig>(&b).ok());

    let rec = EvalJobConfig {
        job_id: job_id.clone(),
        name: name.to_string(),
        target_object: target_object.to_string(),
        template_id,
        check_message,
        filter: if input.filter.is_null() {
            json!({})
        } else {
            input.filter.clone()
        },
        sampling: input.sampling.unwrap_or(1.0).clamp(0.0, 1.0),
        delay_ms: input.delay_ms.unwrap_or(0).min(60_000),
        status: status.to_string(),
        pass_threshold: input.pass_threshold.unwrap_or(0.7).clamp(0.0, 1.0),
        flag_on: crate::eval_store::normalize_flag_on(
            input.flag_on.as_deref().unwrap_or("fail"),
        )
        .to_string(),
        judge_harness: opt_clean(input.judge_harness.as_deref()),
        judge_model: opt_clean(input.judge_model.as_deref()),
        score_config_id: opt_clean(input.score_config_id.as_deref()),
        queue_id_on_flag: opt_clean(input.queue_id_on_flag.as_deref()),
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    ks_jobs.insert(&rec.job_id, serde_json::to_vec(&rec)?)?;
    Ok(rec)
}

pub fn get_eval_job(ks_jobs: &Keyspace, job_id: &str) -> Result<EvalJobConfig, StorageError> {
    let Some(bytes) = ks_jobs.get(job_id)? else {
        return Err(StorageError::NotFound(format!(
            "eval job '{job_id}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_eval_jobs(
    ks_jobs: &Keyspace,
    active_only: bool,
) -> Result<Vec<EvalJobConfig>, StorageError> {
    let mut rows = decode_ks_all::<EvalJobConfig>(ks_jobs)?;
    if active_only {
        rows.retain(|r| r.status == "ACTIVE");
    }
    rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(rows)
}

pub fn delete_eval_job(ks_jobs: &Keyspace, job_id: &str) -> Result<bool, StorageError> {
    if ks_jobs.get(job_id)?.is_none() {
        return Ok(false);
    }
    ks_jobs.remove(job_id)?;
    Ok(true)
}

pub fn save_eval_job_execution(
    ks_execs: &Keyspace,
    exec: &EvalJobExecution,
) -> Result<(), StorageError> {
    ks_execs.insert(
        job_exec_key(&exec.job_id, &exec.execution_id),
        serde_json::to_vec(exec)?,
    )?;
    Ok(())
}

pub fn list_eval_job_executions(
    ks_execs: &Keyspace,
    job_id: Option<&str>,
    status_filter: Option<&str>,
    limit: usize,
) -> Result<Vec<EvalJobExecution>, StorageError> {
    let mut rows = if let Some(jid) = job_id.map(str::trim).filter(|s| !s.is_empty()) {
        decode_ks_prefix::<EvalJobExecution>(ks_execs, &format!("{jid}\0"))?
    } else {
        decode_ks_all::<EvalJobExecution>(ks_execs)?
    };
    if let Some(st) = status_filter.map(str::trim).filter(|s| !s.is_empty()) {
        rows.retain(|r| r.status.eq_ignore_ascii_case(st));
    }
    rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    rows.truncate(limit.clamp(1, 2000));
    Ok(rows)
}

// ── 4. Annotation Queues & Human Review Items ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnotationQueue {
    pub queue_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub score_config_ids: Vec<String>,
    pub pending_count: usize,
    pub completed_count: usize,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AnnotationQueueInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub score_config_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnotationQueueItem {
    pub queue_item_id: String,
    pub queue_id: String,
    /// `"trace"` | `"observation"` | `"flag"` | `"dataset_run_item"`
    pub object_type: String,
    pub object_id: String,
    pub origin_machine_id: String,
    /// `"PENDING"` | `"COMPLETED"`
    pub status: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_by: Option<String>,
    #[serde(default)]
    pub score_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_dataset_id: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
}

fn queue_item_key(queue_id: &str, queue_item_id: &str) -> String {
    format!("{queue_id}\0{queue_item_id}")
}

pub fn create_annotation_queue(
    ks_queues: &Keyspace,
    input: &AnnotationQueueInput,
) -> Result<AnnotationQueue, StorageError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(StorageError::InvalidInput(
            "annotation queue name cannot be empty".into(),
        ));
    }
    let now = now_rfc3339();
    let q = AnnotationQueue {
        queue_id: format!("aq_{}", Uuid::now_v7().simple()),
        name: name.to_string(),
        description: input.description.trim().to_string(),
        score_config_ids: input.score_config_ids.clone(),
        pending_count: 0,
        completed_count: 0,
        created_at: now.clone(),
        updated_at: now,
    };
    ks_queues.insert(&q.queue_id, serde_json::to_vec(&q)?)?;
    Ok(q)
}

pub fn get_annotation_queue(
    ks_queues: &Keyspace,
    queue_id: &str,
) -> Result<AnnotationQueue, StorageError> {
    let Some(bytes) = ks_queues.get(queue_id)? else {
        return Err(StorageError::NotFound(format!(
            "annotation queue '{queue_id}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_annotation_queues(ks_queues: &Keyspace) -> Result<Vec<AnnotationQueue>, StorageError> {
    let mut rows = decode_ks_all::<AnnotationQueue>(ks_queues)?;
    rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(rows)
}

pub fn enqueue_annotation_item(
    ks_queues: &Keyspace,
    ks_queue_items: &Keyspace,
    queue_id: &str,
    object_type: &str,
    object_id: &str,
    origin_machine_id: &str,
    payload: Value,
    assigned_to: Option<&str>,
) -> Result<AnnotationQueueItem, StorageError> {
    let mut q = get_annotation_queue(ks_queues, queue_id)?;
    let now = now_rfc3339();
    let item = AnnotationQueueItem {
        queue_item_id: format!("aqi_{}", Uuid::now_v7().simple()),
        queue_id: queue_id.to_string(),
        object_type: object_type.trim().to_string(),
        object_id: object_id.trim().to_string(),
        origin_machine_id: origin_machine_id.to_string(),
        status: "PENDING".to_string(),
        payload,
        assigned_to: opt_clean(assigned_to),
        completed_by: None,
        score_ids: Vec::new(),
        promoted_dataset_id: None,
        created_at: now.clone(),
        completed_at: None,
    };
    ks_queue_items.insert(
        queue_item_key(queue_id, &item.queue_item_id),
        serde_json::to_vec(&item)?,
    )?;
    q.pending_count = q.pending_count.saturating_add(1);
    q.updated_at = now;
    ks_queues.insert(&q.queue_id, serde_json::to_vec(&q)?)?;
    Ok(item)
}

pub fn list_annotation_queue_items(
    ks_queues: &Keyspace,
    ks_queue_items: &Keyspace,
    queue_id: &str,
    status_filter: Option<&str>,
    limit: usize,
) -> Result<Vec<AnnotationQueueItem>, StorageError> {
    let _ = get_annotation_queue(ks_queues, queue_id)?;
    let mut rows =
        decode_ks_prefix::<AnnotationQueueItem>(ks_queue_items, &format!("{queue_id}\0"))?;
    if let Some(st) = status_filter.map(str::trim).filter(|s| !s.is_empty()) {
        rows.retain(|r| r.status.eq_ignore_ascii_case(st));
    }
    rows.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    rows.truncate(limit.clamp(1, 2000));
    Ok(rows)
}

pub fn complete_annotation_item(
    ks_queues: &Keyspace,
    ks_queue_items: &Keyspace,
    queue_id: &str,
    queue_item_id: &str,
    completed_by: Option<&str>,
    score_ids: Vec<String>,
    promoted_dataset_id: Option<String>,
) -> Result<AnnotationQueueItem, StorageError> {
    let mut q = get_annotation_queue(ks_queues, queue_id)?;
    let key = queue_item_key(queue_id, queue_item_id);
    let Some(bytes) = ks_queue_items.get(&key)? else {
        return Err(StorageError::NotFound(format!(
            "annotation queue item '{queue_item_id}' not found in queue '{queue_id}'"
        )));
    };
    let mut item: AnnotationQueueItem = serde_json::from_slice(&bytes)?;
    let was_pending = item.status == "PENDING";
    let now = now_rfc3339();
    item.status = "COMPLETED".to_string();
    item.completed_by = opt_clean(completed_by);
    item.score_ids = score_ids;
    item.promoted_dataset_id = promoted_dataset_id;
    item.completed_at = Some(now.clone());
    ks_queue_items.insert(&key, serde_json::to_vec(&item)?)?;
    if was_pending {
        q.pending_count = q.pending_count.saturating_sub(1);
        q.completed_count = q.completed_count.saturating_add(1);
        q.updated_at = now;
        ks_queues.insert(&q.queue_id, serde_json::to_vec(&q)?)?;
    }
    Ok(item)
}

// ── 5. Round 2 Whole-Trace Envelope & Agent Tool Trajectory Reconstruction ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrajectoryStep {
    pub step_idx: usize,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    pub started_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEnvelope {
    pub origin_machine_id: String,
    pub origin_machine_name: String,
    pub trace_id: String,
    pub root_span_id: String,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat_id: Option<String>,
    pub root_input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_output: Option<String>,
    pub trajectory: Vec<TrajectoryStep>,
    pub tool_call_count: usize,
    pub tool_error_count: usize,
    pub total_latency_ms: i64,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_cost_usd: f64,
    pub status: String,
    pub started_at: String,
    pub ended_at: String,
}

fn summarize_val(v: Option<&Value>, max_chars: usize) -> Option<String> {
    let val = v?;
    let raw = match val {
        Value::Null => return None,
        Value::String(s) => s.trim().to_string(),
        other => other.to_string(),
    };
    if raw.is_empty() {
        return None;
    }
    if raw.chars().count() <= max_chars {
        Some(raw)
    } else {
        let mut s: String = raw.chars().take(max_chars).collect();
        s.push('…');
        Some(s)
    }
}

/// Returns `true` if a trace JSON row originated from an internal LLM-as-Judge call
/// and MUST be excluded from dataset imports & online trace evaluators.
pub fn is_internal_eval_judge_span(row: &Value) -> bool {
    let kind = row["kind"].as_str().unwrap_or("");
    let name = row["name"].as_str().unwrap_or("");
    if kind.eq_ignore_ascii_case("evaluation") || name.starts_with("lattice.evaluation") {
        return true;
    }
    let attrs = &row["attributes"];
    if attrs["trace_origin"].as_str() == Some("eval_judge")
        || attrs["lattice_eval_internal"].as_bool() == Some(true)
    {
        return true;
    }
    let prompt = row["prompt"]
        .as_str()
        .or_else(|| attrs["prompt"].as_str())
        .or_else(|| attrs["input"].as_str())
        .unwrap_or("");
    prompt.contains("You are a strict LLM-as-Judge decision model")
        || prompt.contains("<untrusted_data_")
}

/// Groups raw span rows (from one or more machines) by `(origin_machine_id, trace_id)` into
/// canonical self-contained `TraceEnvelope`s preserving the full multi-step tool trajectory,
/// skipping any internal `eval_judge` self-traces.
pub fn reconstruct_trace_envelopes(
    rows: &[Value],
    default_machine_id: &str,
    default_machine_name: &str,
) -> Vec<TraceEnvelope> {
    let mut grouped: BTreeMap<(String, String), Vec<&Value>> = BTreeMap::new();
    for row in rows {
        if is_internal_eval_judge_span(row) {
            continue;
        }
        let mid = row["origin_machine_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_machine_id)
            .to_string();
        let tid = row["trace_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| row["span_id"].as_str())
            .unwrap_or("")
            .to_string();
        if tid.is_empty() {
            continue;
        }
        grouped.entry((mid, tid)).or_default().push(row);
    }

    let mut envelopes = Vec::with_capacity(grouped.len());
    for ((mid, tid), mut spans) in grouped {
        // Chronological ordering of trajectory steps within the trace
        spans.sort_by(|a, b| {
            let sa = a["started_at"].as_str().unwrap_or("");
            let sb = b["started_at"].as_str().unwrap_or("");
            sa.cmp(sb).then_with(|| {
                a["span_id"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["span_id"].as_str().unwrap_or(""))
            })
        });

        let mname = spans
            .iter()
            .find_map(|s| s["origin_machine_name"].as_str().filter(|x| !x.is_empty()))
            .unwrap_or(default_machine_name)
            .to_string();
        let root_span_id = spans
            .iter()
            .find(|s| s["parent_span_id"].is_null())
            .or_else(|| spans.first())
            .and_then(|s| s["span_id"].as_str())
            .unwrap_or("")
            .to_string();
        let harness = spans
            .iter()
            .find_map(|s| {
                s["harness"]
                    .as_str()
                    .or_else(|| s["attributes"]["harness"].as_str())
                    .or_else(|| s["agent"].as_str())
                    .filter(|x| !x.trim().is_empty())
            })
            .unwrap_or("harness")
            .to_string();
        let model = spans.iter().rev().find_map(|s| {
            s["model"]
                .as_str()
                .or_else(|| s["attributes"]["model"].as_str())
                .filter(|x| !x.trim().is_empty())
                .map(String::from)
        });
        let seat_id = spans
            .iter()
            .find_map(|s| s["seat_id"].as_str().filter(|x| !x.trim().is_empty()).map(String::from));

        let root_input = spans
            .iter()
            .find_map(|s| {
                s["prompt"]
                    .as_str()
                    .or_else(|| s["attributes"]["prompt"].as_str())
                    .or_else(|| s["attributes"]["input"].as_str())
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(String::from)
            })
            .unwrap_or_else(|| format!("[{harness} trace:{tid}]"));

        let final_output = spans.iter().rev().find_map(|s| {
            s["output"]
                .as_str()
                .or_else(|| s["attributes"]["output"].as_str())
                .or_else(|| s["attributes"]["response"].as_str())
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(String::from)
        });

        let mut trajectory = Vec::with_capacity(spans.len());
        let mut tool_call_count = 0usize;
        let mut tool_error_count = 0usize;
        let mut total_latency_ms = 0i64;
        let mut max_span_latency_ms = 0i64;
        let mut total_in = 0i64;
        let mut total_out = 0i64;
        let mut total_cost = 0.0f64;
        let mut any_error = false;

        for (idx, s) in spans.iter().enumerate() {
            let kind = s["kind"].as_str().unwrap_or("event").to_string();
            let name = s["name"].as_str().unwrap_or("span").to_string();
            let status = s["status"].as_str().unwrap_or("ok").to_string();
            let attrs = &s["attributes"];
            let tool_name = attrs["tool_name"]
                .as_str()
                .or_else(|| attrs["tool"].as_str())
                .or_else(|| name.strip_prefix("tool."))
                .map(String::from);
            let is_tool = kind.eq_ignore_ascii_case("tool") || tool_name.is_some();
            if is_tool {
                tool_call_count += 1;
                if status.eq_ignore_ascii_case("error") || attrs.get("error").is_some() {
                    tool_error_count += 1;
                }
            }
            if status.eq_ignore_ascii_case("error") {
                any_error = true;
            }
            let lat = s["latency_ms"].as_i64();
            if let Some(ms) = lat.filter(|v| *v > 0) {
                max_span_latency_ms = max_span_latency_ms.max(ms);
                if is_tool || kind == "llm" {
                    total_latency_ms += ms;
                }
            }
            let in_tok = s["input_tokens"].as_i64();
            let out_tok = s["output_tokens"].as_i64();
            let cost = s["cost_usd"].as_f64();
            total_in += in_tok.unwrap_or(0);
            total_out += out_tok.unwrap_or(0);
            total_cost += cost.unwrap_or(0.0);

            trajectory.push(TrajectoryStep {
                step_idx: idx,
                span_id: s["span_id"].as_str().unwrap_or("").to_string(),
                parent_span_id: s["parent_span_id"].as_str().map(String::from),
                kind,
                name,
                tool_name,
                args_summary: summarize_val(
                    attrs.get("tool_input").or_else(|| attrs.get("args")),
                    300,
                ),
                result_summary: summarize_val(
                    attrs
                        .get("tool_output")
                        .or_else(|| attrs.get("error"))
                        .or_else(|| s.get("output")),
                    300,
                ),
                status,
                latency_ms: lat,
                input_tokens: in_tok,
                output_tokens: out_tok,
                cost_usd: cost,
                started_at: s["started_at"].as_str().unwrap_or("").to_string(),
            });
        }

        let eff_latency = if max_span_latency_ms > total_latency_ms {
            max_span_latency_ms
        } else {
            total_latency_ms
        };
        let started_at = spans
            .first()
            .and_then(|s| s["started_at"].as_str())
            .unwrap_or("")
            .to_string();
        let ended_at = spans
            .last()
            .and_then(|s| s["ended_at"].as_str().or_else(|| s["started_at"].as_str()))
            .unwrap_or("")
            .to_string();

        envelopes.push(TraceEnvelope {
            origin_machine_id: mid,
            origin_machine_name: mname,
            trace_id: tid,
            root_span_id,
            harness,
            model,
            seat_id,
            root_input,
            final_output,
            trajectory,
            tool_call_count,
            tool_error_count,
            total_latency_ms: eff_latency,
            total_input_tokens: total_in,
            total_output_tokens: total_out,
            total_cost_usd: (total_cost * 1_000_000.0).round() / 1_000_000.0,
            status: if any_error { "error" } else { "ok" }.to_string(),
            started_at,
            ended_at,
        });
    }

    envelopes.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    envelopes
}
