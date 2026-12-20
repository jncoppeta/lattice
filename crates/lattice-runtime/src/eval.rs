use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lattice_adapters::{
    JudgeHarnessCatalog, discover_authenticated_judge_models, invoke_judge_headless,
};
use lattice_core::utc::UtcDateTime;
use lattice_core::validate::SchemaRegistry;
use lattice_storage::{
    EvalDatasetItem, EvalFlagRecord, EvalJobConfig, EvalJobExecution, EvalJudgeConfig,
    EvalJudgeStatusSnapshot, EvalResultRecord, EvalRunRecord, EvalTarget, ScoreFilter,
    ScoreUpsertInput, Storage, StorageError, normalize_decision_mode, seat_id_matches,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::{Semaphore, broadcast, watch};
use uuid::Uuid;

use crate::eval_evaluators::{
    EvaluatorSpec, build_nonce_isolated_judge_prompt, calibrate_judge_vs_human, compare_eval_runs,
    redact_eval_value, run_budget_evaluator, run_deterministic_evaluator,
    run_sandbox_verifier_with_origin, run_trajectory_evaluator,
};
use crate::eval_mesh::{
    EvalProgressEvent, ProviderRateLimiter, backoff_ms_with_jitter, new_progress_bus,
};

#[derive(Debug, Error)]
pub enum EvalError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("candidate bundle validation failed: {0}")]
    Validation(String),
    #[error("SEC-03 hard guardrail blocked mutation: {0}")]
    GuardrailBlocked(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailDecision {
    Tier1AutoApplyEligible,
    Tier2RequiresApproval,
    Tier3HardBlocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardrailReport {
    pub decision: GuardrailDecision,
    pub reasons: Vec<String>,
}

/// Deterministic AST/JSON diff verifier enforcing `SEC-03` & `ADR-0017` tiered Evaluator guardrails.
pub fn verify_bundle_mutation_guardrails(
    base_doc: &Value,
    candidate_doc: &Value,
    max_retry_ceiling: u64,
    max_cycle_ceiling: u64,
) -> GuardrailReport {
    let mut blocked = Vec::new();
    let mut needs_approval = Vec::new();

    if candidate_doc.get("kind").and_then(|v| v.as_str()) != Some("AgentBundle") {
        blocked.push("SEC-03: evaluator cannot mutate non-AgentBundle or self EvaluationPolicy".into());
    }

    if base_doc["metadata"]["id"] != candidate_doc["metadata"]["id"] {
        blocked.push("SEC-03: candidate must keep the same metadata.id".into());
    }
    if base_doc["metadata"]["version"] == candidate_doc["metadata"]["version"] {
        blocked.push("AT-07: candidate must bump metadata.version (immutable versioning)".into());
    }

    // Tier 3: Escalation policy & workspace defaults cannot be weakened/mutated automatically
    if base_doc.get("escalation_policy") != candidate_doc.get("escalation_policy") {
        blocked.push("SEC-03: escalation_policy mutation is hard-blocked".into());
    }
    if base_doc.get("workspace") != candidate_doc.get("workspace") {
        blocked.push("SEC-03: bundle workspace security/mode mutation is hard-blocked".into());
    }

    // Inspect roles
    let base_roles = base_doc["roles"].as_object();
    let cand_roles = candidate_doc["roles"].as_object();
    if let (Some(br), Some(cr)) = (base_roles, cand_roles) {
        if br.len() != cr.len() {
            needs_approval.push("Tier 2: adding or removing roles requires approval".into());
        }
        for (role_name, cand_role) in cr {
            match br.get(role_name) {
                None => {
                    blocked.push(format!(
                        "SEC-03: introducing new role '{role_name}' with unapproved permissions is blocked"
                    ));
                }
                Some(base_role) => {
                    if base_role.get("permissions") != cand_role.get("permissions") {
                        blocked.push(format!(
                            "SEC-03: role '{role_name}' permissions mutation is hard-blocked"
                        ));
                    }
                    if base_role.get("tools") != cand_role.get("tools") {
                        blocked.push(format!(
                            "SEC-03: role '{role_name}' tools expansion/mutation is hard-blocked"
                        ));
                    }
                    if base_role.get("harness") != cand_role.get("harness")
                        || base_role.get("model") != cand_role.get("model")
                    {
                        needs_approval.push(format!(
                            "Tier 2: role '{role_name}' changed harness or model"
                        ));
                    }
                }
            }
        }
    }

    // Inspect graph topology, workspace modes, retries, cycle ceilings
    if base_doc["graph"]["entry"] != candidate_doc["graph"]["entry"] {
        needs_approval.push("Tier 2: graph.entry topology change requires approval".into());
    }
    let base_steps = base_doc["graph"]["steps"].as_object();
    let cand_steps = candidate_doc["graph"]["steps"].as_object();
    if let (Some(bs), Some(cs)) = (base_steps, cand_steps) {
        let base_keys: std::collections::BTreeSet<_> = bs.keys().collect();
        let cand_keys: std::collections::BTreeSet<_> = cs.keys().collect();
        if base_keys != cand_keys {
            needs_approval.push("Tier 2: adding or removing graph steps requires approval".into());
        }

        for (sid, cstep) in cs {
            if let Some(bstep) = bs.get(sid) {
                if bstep.get("workspace") != cstep.get("workspace") {
                    blocked.push(format!(
                        "SEC-03: step '{sid}' workspace mode/binding mutation is hard-blocked"
                    ));
                }
                if bstep.get("kind") != cstep.get("kind") {
                    needs_approval.push(format!("Tier 2: step '{sid}' changed step kind"));
                }
                if let Some(max_attempts) = cstep
                    .get("retry")
                    .and_then(|r| r.get("max_attempts"))
                    .and_then(|v| v.as_u64())
                    && max_attempts > max_retry_ceiling
                {
                    blocked.push(format!(
                        "SEC-03: step '{sid}' retry.max_attempts ({max_attempts}) exceeds ceiling ({max_retry_ceiling})"
                    ));
                }
                if let Some(trans) = cstep.get("transitions").and_then(|t| t.as_object()) {
                    let btrans = bstep.get("transitions").and_then(|t| t.as_object());
                    for (trig, edge) in trans {
                        if let Some(max_it) = edge.get("max_iterations").and_then(|v| v.as_u64())
                            && max_it > max_cycle_ceiling
                        {
                            blocked.push(format!(
                                "SEC-03: step '{sid}.{trig}' max_iterations ({max_it}) exceeds ceiling ({max_cycle_ceiling})"
                            ));
                        }
                        let c_tgt = edge
                            .as_str()
                            .or_else(|| edge.get("target").and_then(|v| v.as_str()));
                        let b_tgt = btrans.and_then(|bt| bt.get(trig)).and_then(|e| {
                            e.as_str()
                                .or_else(|| e.get("target").and_then(|v| v.as_str()))
                        });
                        if c_tgt != b_tgt {
                            needs_approval.push(format!(
                                "Tier 2: step '{sid}' transition '{trig}' target changed ({b_tgt:?} -> {c_tgt:?})"
                            ));
                        }
                    }
                }
            }
        }
    }

    if !blocked.is_empty() {
        GuardrailReport {
            decision: GuardrailDecision::Tier3HardBlocked,
            reasons: blocked,
        }
    } else if !needs_approval.is_empty() {
        GuardrailReport {
            decision: GuardrailDecision::Tier2RequiresApproval,
            reasons: needs_approval,
        }
    } else {
        GuardrailReport {
            decision: GuardrailDecision::Tier1AutoApplyEligible,
            reasons: vec!["Only Tier-1 bounded prompt/criteria/validation/retry refinements changed".into()],
        }
    }
}

/// Runs native local Evaluation over SQLite traces & transcripts (`AT-09`, `ADR-0017`, `SEC-03`),
/// without requiring any external observability service (`CON-10`).
pub fn run_local_evaluation(
    store: &mut Storage,
    schemas: &SchemaRegistry,
    target_bundle_id: &str,
    candidate_yaml: Option<&str>,
    auto_apply: bool,
) -> Result<Value, EvalError> {
    let (base_version, base_doc) = store.get_bundle(target_bundle_id, None)?;
    let traces = store.list_traces(None, Some(target_bundle_id))?;

    let mut total_spans = 0u64;
    let mut run_ok = 0u64;
    let mut run_fail = 0u64;
    let mut latency_sum = 0i64;
    let mut latency_count = 0i64;
    let mut known_cost_sum = 0.0f64;
    let mut known_cost_spans = 0u64;
    let mut unknown_cost_spans = 0u64;
    let mut total_in_tokens = 0i64;
    let mut total_out_tokens = 0i64;

    for sp in &traces {
        total_spans += 1;
        let kind = sp["kind"].as_str().unwrap_or("");
        let status = sp["status"].as_str().unwrap_or("");
        if kind == "bundle" {
            if status == "ok" {
                run_ok += 1;
            } else {
                run_fail += 1;
            }
        }
        if let Some(ms) = sp["latency_ms"].as_i64() {
            latency_sum += ms;
            latency_count += 1;
        }
        if let Some(i) = sp["input_tokens"].as_i64() {
            total_in_tokens += i;
        }
        if let Some(o) = sp["output_tokens"].as_i64() {
            total_out_tokens += o;
        }
        if let Some(c) = sp["cost_usd"].as_f64() {
            known_cost_sum += c;
            known_cost_spans += 1;
        } else if kind == "agent" {
            unknown_cost_spans += 1;
        }
    }

    let avg_latency_ms = if latency_count > 0 {
        Some(latency_sum / latency_count)
    } else {
        None
    };
    let observed_cost_usd = if known_cost_spans > 0 && unknown_cost_spans == 0 {
        Some(known_cost_sum)
    } else {
        // CONV-02: never fabricate cost when any invoked adapter omitted cost_usd
        None
    };

    let mut candidate_outcome = json!({
        "evaluated": false,
        "applied_version": null,
        "guardrail": null,
    });

    if let Some(cand_yaml) = candidate_yaml {
        let cand_doc = schemas
            .validate_bundle_yaml(cand_yaml)
            .map_err(|e| EvalError::Validation(e.to_string()))?;

        let report = verify_bundle_mutation_guardrails(&base_doc, &cand_doc, 3, 5);
        match report.decision {
            GuardrailDecision::Tier3HardBlocked => {
                let trace_id = format!("tr_{}", Uuid::now_v7().simple());
                let _ = store.record_trace_span(
                    &trace_id,
                    None,
                    Some(target_bundle_id),
                    Some(&base_version),
                    None,
                    None,
                    Some("evaluator"),
                    None,
                    "evaluation",
                    "lattice.evaluation.run",
                    "error",
                    Some(0),
                    None,
                    None,
                    None,
                    &json!({ "guardrail_decision": "tier3_hard_blocked", "reasons": report.reasons }),
                );
                return Err(EvalError::GuardrailBlocked(report.reasons.join("; ")));
            }
            GuardrailDecision::Tier2RequiresApproval => {
                candidate_outcome = json!({
                    "evaluated": true,
                    "applied_version": null,
                    "requires_approval": true,
                    "guardrail": report,
                });
            }
            GuardrailDecision::Tier1AutoApplyEligible => {
                let applied_version = if auto_apply {
                    let summary = store.register_bundle(cand_yaml, &cand_doc)?;
                    Some(summary.version)
                } else {
                    None
                };
                candidate_outcome = json!({
                    "evaluated": true,
                    "applied_version": applied_version,
                    "requires_approval": false,
                    "guardrail": report,
                });
            }
        }
    }

    let trace_id = format!("tr_{}", Uuid::now_v7().simple());
    let span_id = store.record_trace_span(
        &trace_id,
        None,
        Some(target_bundle_id),
        Some(&base_version),
        None,
        None,
        Some("evaluator"),
        None,
        "evaluation",
        "lattice.evaluation.run",
        "ok",
        Some(0),
        None,
        None,
        None,
        &json!({
            "analyzed_spans": total_spans,
            "completed_runs": run_ok,
            "failed_runs": run_fail,
            "candidate": candidate_outcome,
        }),
    )?;

    Ok(json!({
        "evaluation_span_id": span_id,
        "target_bundle_id": target_bundle_id,
        "base_version": base_version,
        "local_only": true,
        "metrics": {
            "analyzed_spans": total_spans,
            "completed_runs": run_ok,
            "failed_runs": run_fail,
            "avg_latency_ms": avg_latency_ms,
            "total_input_tokens": total_in_tokens,
            "total_output_tokens": total_out_tokens,
            "observed_cost_usd": observed_cost_usd,
            "unknown_cost_spans": unknown_cost_spans,
        },
        "candidate": candidate_outcome,
    }))
}

// ── LLM-as-Judge Decision Model Resolver, Fallback Tracker & Dataset Loop Runner ──

fn pick_best_judge_model_for_harness(cat: &JudgeHarnessCatalog) -> Option<String> {
    if cat.models.is_empty() {
        return cat.default_model.clone();
    }
    // Prefer fast decision models (low latency, high accuracy for structured pass/fail judging)
    for pref in [
        "claude-haiku-5-5",
        "opencode-go/claude-haiku-5-5",
        "opencode-go/deepseek-v4.1-flash",
        "opencode/muse-ember-1.1-free",
        "gpt-6.1-sol",
        "gpt-6.2-sol",
        "gpt-6.1-terra",
        "grok-4.6",
        "gemini-4-hydrogen",
        "gemini-4-neon-medium",
        "gemini-4-neon-high",
        "claude-sonnet-5-5",
    ] {
        if let Some(m) = cat.models.iter().find(|m| m.slug == pref) {
            return Some(m.slug.clone());
        }
    }
    if let Some(fast) = cat
        .models
        .iter()
        .find(|m| m.decision_tier == "fast_decision")
    {
        return Some(fast.slug.clone());
    }
    if let Some(rec) = cat.models.iter().find(|m| m.recommended_for_judge) {
        return Some(rec.slug.clone());
    }
    cat.default_model
        .clone()
        .or_else(|| cat.models.first().map(|m| m.slug.clone()))
}

fn pick_auto_authenticated_judge(
    catalogs: &[JudgeHarnessCatalog],
    exclude: Option<(&str, &str)>,
) -> (String, String) {
    // Prefer real authenticated harnesses in decision-model priority order
    let pref_order = ["opencode", "codex", "claude", "grok", "agy", "cursor-agent"];
    for pref in pref_order {
        if let Some(cat) = catalogs
            .iter()
            .find(|c| c.harness == pref && c.installed && c.authenticated)
            && let Some(model) = pick_best_judge_model_for_harness(cat)
            && exclude.is_none_or(|(eh, em)| eh != cat.harness || em != model)
        {
            return (cat.harness.clone(), model);
        }
    }
    // Try any other authenticated custom profile/endpoint
    for cat in catalogs {
        if cat.harness == "mock" || !cat.installed || !cat.authenticated {
            continue;
        }
        if let Some(model) = pick_best_judge_model_for_harness(cat)
            && exclude.is_none_or(|(eh, em)| eh != cat.harness || em != model)
        {
            return (cat.harness.clone(), model);
        }
    }
    ("mock".to_string(), "mock-decision-v1".to_string())
}

fn is_pair_available(
    catalogs: &[JudgeHarnessCatalog],
    harness: &str,
    model: &str,
) -> Result<String, String> {
    if harness.eq_ignore_ascii_case("mock") {
        let m = if model.trim().is_empty() || model.eq_ignore_ascii_case("auto") {
            "mock-decision-v1"
        } else {
            model.trim()
        };
        return Ok(m.to_string());
    }
    let Some(cat) = catalogs
        .iter()
        .find(|c| c.harness.eq_ignore_ascii_case(harness) || c.provider.eq_ignore_ascii_case(harness))
    else {
        return Err(format!("harness '{harness}' is not installed"));
    };
    if !cat.installed {
        return Err(format!("harness '{}' is not installed on this machine", cat.harness));
    }
    if !cat.authenticated {
        return Err(format!(
            "harness '{}' is not authenticated ({})",
            cat.harness, cat.auth_source
        ));
    }
    let m = model.trim();
    if m.is_empty() || m.eq_ignore_ascii_case("auto") || m.eq_ignore_ascii_case("default") {
        return pick_best_judge_model_for_harness(cat)
            .ok_or_else(|| format!("harness '{}' has no available models", cat.harness));
    }
    // Match exact slug or trailing model segment (e.g. `claude-haiku-5-5`)
    if let Some(found) = cat
        .models
        .iter()
        .find(|opt| opt.slug.eq_ignore_ascii_case(m))
    {
        return Ok(found.slug.clone());
    }
    Err(format!(
        "model '{m}' is no longer available from provider '{}'",
        cat.harness
    ))
}

/// Evaluates whether the configured LLM-as-Judge model is currently available from its
/// authenticated provider; if unavailable, selects a fallback model and returns a structured
/// status snapshot for the Web UI `(i)` Info badge and Evaluator menu.
pub fn resolve_eval_judge_status(
    cfg: &EvalJudgeConfig,
    catalogs: &[JudgeHarnessCatalog],
) -> EvalJudgeStatusSnapshot {
    let now = UtcDateTime::now().to_rfc3339();
    let cfg_h = cfg.harness.trim();
    let cfg_m = cfg.model.trim();

    if cfg_h.is_empty() || cfg_h.eq_ignore_ascii_case("auto") {
        let (eff_h, eff_m) = pick_auto_authenticated_judge(catalogs, None);
        return EvalJudgeStatusSnapshot {
            configured_harness: "auto".to_string(),
            configured_model: if cfg_m.is_empty() {
                "auto".to_string()
            } else {
                cfg_m.to_string()
            },
            effective_harness: eff_h,
            effective_model: eff_m,
            configured_available: true,
            fallback_active: false,
            fallback_reason: None,
            checked_at: now,
        };
    }

    match is_pair_available(catalogs, cfg_h, cfg_m) {
        Ok(resolved_model) => EvalJudgeStatusSnapshot {
            configured_harness: cfg_h.to_string(),
            configured_model: if cfg_m.is_empty() {
                "auto".to_string()
            } else {
                cfg_m.to_string()
            },
            effective_harness: cfg_h.to_string(),
            effective_model: resolved_model,
            configured_available: true,
            fallback_active: false,
            fallback_reason: None,
            checked_at: now,
        },
        Err(reason) => {
            // Walk user fallback chain first, then auto-pick best authenticated decision model
            let mut chosen: Option<(String, String)> = None;
            for fb in &cfg.fallback_chain {
                if let Ok(m) = is_pair_available(catalogs, &fb.harness, &fb.model) {
                    chosen = Some((fb.harness.clone(), m));
                    break;
                }
            }
            let (eff_h, eff_m) =
                chosen.unwrap_or_else(|| pick_auto_authenticated_judge(catalogs, Some((cfg_h, cfg_m))));
            let fallback_msg = format!(
                "Configured LLM-as-Judge ({cfg_h}/{cfg_m}) unavailable ({reason}) — fell back to {eff_h}/{eff_m}."
            );
            EvalJudgeStatusSnapshot {
                configured_harness: cfg_h.to_string(),
                configured_model: cfg_m.to_string(),
                effective_harness: eff_h,
                effective_model: eff_m,
                configured_available: false,
                fallback_active: true,
                fallback_reason: Some(fallback_msg),
                checked_at: now,
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParsedJudgeDecision {
    pub decision: String,
    pub score: f64,
    pub rationale: String,
    pub criteria_scores: Value,
}

/// Builds a strict prompt-injection-isolated structured-JSON prompt for an LLM-as-Judge decision model.
/// Wraps untrusted data in randomized XML nonce delimiters and redacts secrets automatically.
pub fn build_decision_judge_prompt(
    item: &EvalDatasetItem,
    run_check_message: &str,
    decision_mode: &str,
    pass_threshold: f64,
) -> String {
    build_nonce_isolated_judge_prompt(item, run_check_message, decision_mode, pass_threshold)
}

/// Extracts and normalizes a structured judge decision JSON from raw LLM output.
pub fn parse_judge_decision_json(raw: &str, pass_threshold: f64) -> Result<ParsedJudgeDecision, String> {
    let trimmed = raw.trim();
    let candidate = if let Some(start) = trimmed.find('{')
        && let Some(end) = trimmed.rfind('}')
        && end >= start
    {
        &trimmed[start..=end]
    } else {
        trimmed
    };
    let parsed: Value = serde_json::from_str(candidate).map_err(|e| {
        let preview: String = trimmed.chars().take(200).collect();
        format!("judge output was not valid JSON ({e}): {preview}")
    })?;

    let raw_dec = parsed["decision"]
        .as_str()
        .or_else(|| parsed["verdict"].as_str())
        .or_else(|| parsed["label"].as_str())
        .map(|s| s.trim().to_ascii_lowercase());

    let raw_score = parsed["score"]
        .as_f64()
        .or_else(|| parsed["score"].as_i64().map(|n| n as f64))
        .or_else(|| parsed["score"].as_str().and_then(|s| s.trim().parse::<f64>().ok()));

    let score = match raw_score {
        Some(s) if s > 1.0 && s <= 5.0 => (s / 5.0).clamp(0.0, 1.0),
        Some(s) if s > 5.0 && s <= 100.0 => (s / 100.0).clamp(0.0, 1.0),
        Some(s) => s.clamp(0.0, 1.0),
        None => match raw_dec.as_deref() {
            Some("pass" | "passed" | "true" | "yes" | "ok") => 1.0,
            Some("fail" | "failed" | "false" | "no") => 0.0,
            _ => 0.0,
        },
    };

    let decision = match raw_dec.as_deref() {
        Some("pass" | "passed" | "true" | "yes" | "ok") => "pass".to_string(),
        Some("fail" | "failed" | "false" | "no") => "fail".to_string(),
        _ => {
            if score >= pass_threshold {
                "pass".to_string()
            } else {
                "fail".to_string()
            }
        }
    };

    let rationale = parsed["rationale"]
        .as_str()
        .or_else(|| parsed["reason"].as_str())
        .or_else(|| parsed["explanation"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let criteria_scores = parsed
        .get("criteria")
        .or_else(|| parsed.get("criteria_scores"))
        .cloned()
        .unwrap_or_else(|| json!({}));

    Ok(ParsedJudgeDecision {
        decision,
        score: (score * 10_000.0).round() / 10_000.0,
        rationale,
        criteria_scores,
    })
}

fn should_flag_decision(flag_on: &str, decision: &str, score: f64, pass_threshold: f64) -> bool {
    match flag_on {
        "pass" => decision == "pass",
        "below_threshold" => score < pass_threshold || decision == "fail",
        _ => decision == "fail" || score < pass_threshold,
    }
}

fn deterministic_sample_hit(target_id: &str, span_id: &str, sampling_rate: f64) -> bool {
    if sampling_rate >= 0.9999 {
        return true;
    }
    if sampling_rate <= 0.0 {
        return false;
    }
    // Deterministic FNV-1a 64-bit hash mapped into [0.0, 1.0)
    let mut h: u64 = 0xcbf29ce484222325;
    for b in target_id.as_bytes().iter().chain(span_id.as_bytes().iter()) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let ratio = (h % 10_000) as f64 / 10_000.0;
    ratio < sampling_rate
}

/// Snapshot of a completed live trace span passed into the online Evaluator.
#[derive(Debug, Clone)]
pub struct LiveTraceEvalSnapshot {
    pub trace_id: String,
    pub span_id: String,
    pub seat_id: Option<String>,
    pub harness: String,
    pub model: Option<String>,
    pub kind: String,
    pub name: String,
    pub status: String,
    pub prompt: Option<String>,
    pub output: Option<String>,
    pub latency_ms: Option<i64>,
    pub cost_usd: Option<f64>,
    pub attributes: Value,
}

fn eval_target_matches_trace(target: &EvalTarget, snap: &LiveTraceEvalSnapshot) -> bool {
    if !target.enabled {
        return false;
    }
    if let Some(ref hf) = target.harness_filter
        && !snap.harness.eq_ignore_ascii_case(hf)
    {
        return false;
    }
    if let Some(ref sf) = target.seat_filter
        && !seat_id_matches(snap.seat_id.as_deref(), sf)
    {
        return false;
    }
    if let Some(ref mf) = target.model_filter {
        let mfl = mf.to_ascii_lowercase();
        let actual_m = snap.model.as_deref().unwrap_or("").to_ascii_lowercase();
        if !actual_m.contains(&mfl) {
            return false;
        }
    }
    if let Some(ref qf) = target.query_filter {
        let qfl = qf.to_ascii_lowercase();
        let in_prompt = snap
            .prompt
            .as_deref()
            .is_some_and(|p| p.to_ascii_lowercase().contains(&qfl));
        let in_output = snap
            .output
            .as_deref()
            .is_some_and(|o| o.to_ascii_lowercase().contains(&qfl));
        let in_name = snap.name.to_ascii_lowercase().contains(&qfl);
        if !in_prompt && !in_output && !in_name {
            return false;
        }
    }
    deterministic_sample_hit(&target.target_id, &snap.span_id, target.sampling_rate)
}

fn eval_job_matches_trace(job: &EvalJobConfig, snap: &LiveTraceEvalSnapshot, local_mid: &str) -> bool {
    if job.status != "ACTIVE" {
        return false;
    }
    if job.target_object == "dataset_run_item" {
        return false;
    }
    let f = &job.filter;
    if let Some(hf) = f["harness"].as_str().map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        && !snap.harness.eq_ignore_ascii_case(hf)
    {
        return false;
    }
    if let Some(mf) = f["machine_id"].as_str().map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all")) {
        let trace_mid = snap
            .attributes
            .get("origin_machine_id")
            .and_then(|v| v.as_str())
            .unwrap_or(local_mid);
        if !trace_mid.eq_ignore_ascii_case(mf) && !(mf.eq_ignore_ascii_case("local") && trace_mid == local_mid) {
            return false;
        }
    }
    if let Some(sf) = f["seat_id"].as_str().map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        && !seat_id_matches(snap.seat_id.as_deref(), sf)
    {
        return false;
    }
    if let Some(kf) = f["kind"].as_str().map(str::trim).filter(|s| !s.is_empty())
        && !snap.kind.eq_ignore_ascii_case(kf)
    {
        return false;
    }
    if let Some(stf) = f["status"].as_str().map(str::trim).filter(|s| !s.is_empty())
        && !snap.status.eq_ignore_ascii_case(stf)
    {
        return false;
    }
    if let Some(min_lat) = f["min_latency_ms"].as_i64()
        && snap.latency_ms.unwrap_or(0) < min_lat
    {
        return false;
    }
    if let Some(modf) = f["model"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        let actual_m = snap.model.as_deref().unwrap_or("").to_ascii_lowercase();
        if !actual_m.contains(&modf.to_ascii_lowercase()) {
            return false;
        }
    }
    if let Some(qf) = f["query"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        let qfl = qf.to_ascii_lowercase();
        let ok = snap.prompt.as_deref().is_some_and(|p| p.to_ascii_lowercase().contains(&qfl))
            || snap.output.as_deref().is_some_and(|o| o.to_ascii_lowercase().contains(&qfl))
            || snap.name.to_ascii_lowercase().contains(&qfl);
        if !ok {
            return false;
        }
    }
    deterministic_sample_hit(&job.job_id, &snap.span_id, job.sampling)
}

#[derive(Debug, Clone, Default)]
pub struct EvalLoopStartRequest {
    pub name: Option<String>,
    pub dataset_id: String,
    pub dataset_version: Option<u64>,
    /// `"retroactive"` (default) | `"experiment"`
    pub run_mode: Option<String>,
    pub rubric: Option<String>,
    pub decision_mode: Option<String>,
    pub pass_threshold: Option<f64>,
    pub judge_harness: Option<String>,
    pub judge_model: Option<String>,
    pub subject_harness: Option<String>,
    pub subject_model: Option<String>,
    pub prompt_version: Option<String>,
    pub git_commit: Option<String>,
    pub target_machines: Vec<String>,
    pub max_judge_cost_usd: Option<f64>,
    pub evaluators: Vec<EvaluatorSpec>,
    pub concurrency: Option<usize>,
    pub max_items: Option<usize>,
}

/// Background looping Evaluator that works through stored datasets (or live trace targets/jobs)
/// using composable zero-cost evaluators + authenticated LLM-as-Judge decision models with
/// rate-limited concurrency, automatic fallback, spend guardrails, crash-resume, and push events.
const MAX_ACTIVE_EVAL_RUNS: usize = 8;
const MAX_EVALUATORS_PER_RUN: usize = 32;
const MAX_CONCURRENT_LIVE_TRACE_EVALS: usize = 16;

#[derive(Clone)]
pub struct EvalRunner {
    store: Arc<Mutex<Storage>>,
    cwd: PathBuf,
    active_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    rate_limiter: ProviderRateLimiter,
    progress_tx: broadcast::Sender<EvalProgressEvent>,
    live_eval_sem: Arc<Semaphore>,
}

impl EvalRunner {
    pub fn new(store: Arc<Mutex<Storage>>, cwd: PathBuf) -> Self {
        Self {
            store,
            cwd,
            active_cancels: Arc::new(Mutex::new(HashMap::new())),
            rate_limiter: ProviderRateLimiter::new(),
            progress_tx: new_progress_bus(),
            live_eval_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_LIVE_TRACE_EVALS)),
        }
    }

    pub fn subscribe_progress(&self) -> broadcast::Receiver<EvalProgressEvent> {
        self.progress_tx.subscribe()
    }

    pub fn discover_catalogs(&self) -> Vec<JudgeHarnessCatalog> {
        let profiles = {
            let st = self.store.lock().unwrap();
            let list = st.list_harness_profiles().unwrap_or_default();
            let mut resolved = Vec::new();
            for p in list {
                if let Ok(r) = st.resolve_harness(&p.name) {
                    resolved.push(r);
                }
            }
            resolved
        };
        discover_authenticated_judge_models(&profiles)
    }

    pub fn judge_status(&self) -> EvalJudgeStatusSnapshot {
        let cfg = { self.store.lock().unwrap().eval_judge_config() };
        let catalogs = self.discover_catalogs();
        let snap = resolve_eval_judge_status(&cfg, &catalogs);
        let _ = self.store.lock().unwrap().save_eval_judge_status(&snap);
        snap
    }

    pub fn cancel_run(&self, eval_run_id: &str) -> bool {
        if let Ok(guard) = self.active_cancels.lock()
            && let Some(tx) = guard.get(eval_run_id)
        {
            let _ = tx.send(true);
            return true;
        }
        false
    }

    pub fn compare_runs(&self, baseline_run_id: &str, candidate_run_id: &str) -> Result<Value, String> {
        let st = self.store.lock().unwrap();
        let base_run = st.get_eval_run(baseline_run_id).map_err(|e| e.to_string())?;
        let cand_run = st.get_eval_run(candidate_run_id).map_err(|e| e.to_string())?;
        let (base_res, _) = st
            .list_eval_results(baseline_run_id, None, 0, 5000)
            .map_err(|e| e.to_string())?;
        let (cand_res, _) = st
            .list_eval_results(candidate_run_id, None, 0, 5000)
            .map_err(|e| e.to_string())?;
        Ok(compare_eval_runs(&base_run, &base_res, &cand_run, &cand_res))
    }

    pub fn calibrate_judge(&self, score_name: Option<&str>, pass_threshold: f64) -> Result<Value, String> {
        let st = self.store.lock().unwrap();
        let (scores, _) = st
            .list_scores(&ScoreFilter {
                name: score_name.map(String::from),
                limit: 5000,
                ..Default::default()
            })
            .map_err(|e| e.to_string())?;
        Ok(calibrate_judge_vs_human(&scores, score_name, pass_threshold))
    }

    /// Creates a persisted `EvalRunRecord` pinned to `dataset_version` and spawns the
    /// rate-limited, semaphore-bounded evaluation pipeline (`retroactive` or `experiment` mode).
    pub fn start_loop_run(&self, req: EvalLoopStartRequest) -> Result<EvalRunRecord, String> {
        let (dataset, mut items) = {
            self.store
                .lock()
                .unwrap()
                .all_eval_dataset_items_at_version(&req.dataset_id, req.dataset_version)
                .map_err(|e| e.to_string())?
        };
        if items.is_empty() {
            return Err(format!(
                "dataset '{}' ({}) has 0 active items to evaluate",
                dataset.name, dataset.dataset_id
            ));
        }
        if let Some(max_n) = req.max_items
            && max_n > 0
            && items.len() > max_n
        {
            items.truncate(max_n);
        }

        let pinned_version = req.dataset_version.unwrap_or(dataset.current_version);
        let run_mode = match req
            .run_mode
            .as_deref()
            .unwrap_or("retroactive")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "experiment" | "replay" | "active" => "experiment".to_string(),
            _ => "retroactive".to_string(),
        };

        let mut evaluators = req.evaluators.clone();
        if evaluators.len() > MAX_EVALUATORS_PER_RUN {
            return Err(format!(
                "evaluators list exceeds maximum of {MAX_EVALUATORS_PER_RUN}"
            ));
        }
        if evaluators.is_empty() {
            evaluators.push(EvaluatorSpec {
                id: "llm_judge".to_string(),
                kind: "llm_judge".to_string(),
                template_id: None,
                score_name: Some("llm_judge".to_string()),
                score_config_id: None,
                config: json!({}),
            });
        }
        let has_llm_judge = evaluators
            .iter()
            .any(|e| e.kind.eq_ignore_ascii_case("llm_judge"));

        let run_check = req
            .rubric
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        // Enforce required check criteria whenever an LLM-as-Judge decision evaluator is included
        if has_llm_judge && run_check.is_none() {
            let missing_check = items
                .iter()
                .filter(|it| it.check.as_deref().map(str::trim).unwrap_or("").is_empty())
                .count();
            if missing_check > 0 {
                return Err(format!(
                    "check_message is required: {missing_check} of {} dataset item(s) do not define a per-item 'check'. Provide a run-level check_message or include 'check' on every dataset item.",
                    items.len()
                ));
            }
        }
        let rubric = run_check.unwrap_or_default();

        let mut judge_cfg = { self.store.lock().unwrap().eval_judge_config() };
        if let Some(ref h) = req.judge_harness
            && !h.trim().is_empty()
        {
            judge_cfg.harness = h.trim().to_string();
        }
        if let Some(ref m) = req.judge_model
            && !m.trim().is_empty()
        {
            judge_cfg.model = m.trim().to_string();
        }

        let decision_mode = normalize_decision_mode(
            req.decision_mode
                .as_deref()
                .unwrap_or(&judge_cfg.decision_mode),
        )
        .to_string();
        let pass_threshold = req
            .pass_threshold
            .unwrap_or(judge_cfg.pass_threshold)
            .clamp(0.0, 1.0);

        let catalogs = self.discover_catalogs();
        let judge_snap = resolve_eval_judge_status(&judge_cfg, &catalogs);
        let _ = self.store.lock().unwrap().save_eval_judge_status(&judge_snap);

        let subject_model = req
            .subject_model
            .clone()
            .or_else(|| items.iter().find_map(|it| it.model.clone()));
        let self_judge_warning = subject_model
            .as_deref()
            .is_some_and(|sm| !sm.is_empty() && sm.eq_ignore_ascii_case(&judge_snap.effective_model));

        let now = UtcDateTime::now().to_rfc3339();
        let eval_run_id = format!("ev_{}", Uuid::now_v7().simple());
        let run_name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("Eval: {}", dataset.name));

        let total_work = items.len().saturating_mul(evaluators.len());
        let run = EvalRunRecord {
            eval_run_id: eval_run_id.clone(),
            name: run_name,
            dataset_id: dataset.dataset_id.clone(),
            dataset_name: dataset.name.clone(),
            dataset_version: pinned_version,
            run_mode: run_mode.clone(),
            status: "running".to_string(),
            decision_mode: decision_mode.clone(),
            rubric: if rubric.is_empty() {
                "(per-item checks)".to_string()
            } else {
                rubric.clone()
            },
            pass_threshold,
            configured_judge_harness: judge_snap.configured_harness.clone(),
            configured_judge_model: judge_snap.configured_model.clone(),
            effective_judge_harness: judge_snap.effective_harness.clone(),
            effective_judge_model: judge_snap.effective_model.clone(),
            fallback_used: judge_snap.fallback_active,
            fallback_reason: judge_snap.fallback_reason.clone(),
            self_judge_warning,
            subject_harness: req.subject_harness.clone(),
            subject_model,
            prompt_version: req.prompt_version.clone(),
            git_commit: req.git_commit.clone(),
            target_machines: req.target_machines.clone(),
            max_judge_cost_usd: req.max_judge_cost_usd,
            peer_status: json!([]),
            evaluators: serde_json::to_value(&evaluators).unwrap_or_else(|_| json!([])),
            total_items: total_work,
            evaluated_items: 0,
            passed_items: 0,
            failed_items: 0,
            flagged_items: 0,
            error_items: 0,
            score_sum: 0.0,
            scored_items: 0,
            avg_score: 0.0,
            pass_rate: 0.0,
            total_cost_usd: 0.0,
            total_latency_ms: 0,
            last_error: None,
            started_at: now.clone(),
            finished_at: None,
            created_at: now.clone(),
            updated_at: now,
        };
        // Atomically reserve an active eval-run slot before saving "running" to prevent DoS/races.
        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut active = self.active_cancels.lock().unwrap();
            if active.len() >= MAX_ACTIVE_EVAL_RUNS {
                return Err(format!(
                    "maximum active eval runs ({MAX_ACTIVE_EVAL_RUNS}) already running; wait or cancel an active run"
                ));
            }
            active.insert(eval_run_id.clone(), cancel_tx);
        }
        if let Err(e) = self.store.lock().unwrap().save_eval_run(&run) {
            self.active_cancels.lock().unwrap().remove(&eval_run_id);
            return Err(e.to_string());
        }

        self.spawn_run_worker(
            run.clone(),
            items,
            evaluators,
            rubric,
            judge_cfg,
            catalogs,
            req.concurrency.unwrap_or(4).clamp(1, 16),
            HashSet::new(),
            cancel_rx,
        );
        Ok(run)
    }

    /// Crash-resumes an `"interrupted"`, `"failed"`, or `"cancelled"` run from its exact pinned
    /// `dataset_version`, skipping already-completed `(item_id, evaluator_id)` pairs!
    pub fn resume_loop_run(
        &self,
        eval_run_id: &str,
        concurrency: Option<usize>,
    ) -> Result<EvalRunRecord, String> {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut active = self.active_cancels.lock().unwrap();
            if active.contains_key(eval_run_id) {
                return Err(format!("eval run '{eval_run_id}' is already running"));
            }
            if active.len() >= MAX_ACTIVE_EVAL_RUNS {
                return Err(format!(
                    "maximum active eval runs ({MAX_ACTIVE_EVAL_RUNS}) already running; wait or cancel an active run"
                ));
            }
            active.insert(eval_run_id.to_string(), cancel_tx);
        }
        let release_slot = |cancels: &Arc<Mutex<HashMap<String, watch::Sender<bool>>>>| {
            cancels.lock().unwrap().remove(eval_run_id);
        };

        let (mut run, items, completed_keys) = {
            let st = self.store.lock().unwrap();
            let run = match st.get_eval_run(eval_run_id) {
                Ok(r) => r,
                Err(e) => {
                    release_slot(&self.active_cancels);
                    return Err(e.to_string());
                }
            };
            if run.status == "running" {
                release_slot(&self.active_cancels);
                return Err(format!("eval run '{eval_run_id}' is already running"));
            }
            let (_, items) = match st
                .all_eval_dataset_items_at_version(&run.dataset_id, Some(run.dataset_version))
            {
                Ok(v) => v,
                Err(e) => {
                    release_slot(&self.active_cancels);
                    return Err(e.to_string());
                }
            };
            let done = match st.completed_eval_result_keys(eval_run_id) {
                Ok(v) => v,
                Err(e) => {
                    release_slot(&self.active_cancels);
                    return Err(e.to_string());
                }
            };
            (run, items, done)
        };

        let mut evaluators: Vec<EvaluatorSpec> =
            serde_json::from_value(run.evaluators.clone()).unwrap_or_default();
        if evaluators.len() > MAX_EVALUATORS_PER_RUN {
            evaluators.truncate(MAX_EVALUATORS_PER_RUN);
        }
        if evaluators.is_empty() {
            evaluators.push(EvaluatorSpec {
                id: "llm_judge".to_string(),
                kind: "llm_judge".to_string(),
                template_id: None,
                score_name: Some("llm_judge".to_string()),
                score_config_id: None,
                config: json!({}),
            });
        }
        let rubric = if run.rubric == "(per-item checks)" {
            String::new()
        } else {
            run.rubric.clone()
        };

        run.status = "running".to_string();
        run.finished_at = None;
        run.updated_at = UtcDateTime::now().to_rfc3339();
        if let Err(e) = self.store.lock().unwrap().save_eval_run(&run) {
            release_slot(&self.active_cancels);
            return Err(e.to_string());
        }

        let judge_cfg = EvalJudgeConfig {
            harness: run.configured_judge_harness.clone(),
            model: run.configured_judge_model.clone(),
            decision_mode: run.decision_mode.clone(),
            pass_threshold: run.pass_threshold,
            ..Default::default()
        };
        let catalogs = self.discover_catalogs();
        self.spawn_run_worker(
            run.clone(),
            items,
            evaluators,
            rubric,
            judge_cfg,
            catalogs,
            concurrency.unwrap_or(4).clamp(1, 16),
            completed_keys,
            cancel_rx,
        );
        Ok(run)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_run_worker(
        &self,
        run: EvalRunRecord,
        items: Vec<EvalDatasetItem>,
        evaluators: Vec<EvaluatorSpec>,
        rubric: String,
        judge_cfg: EvalJudgeConfig,
        catalogs: Vec<JudgeHarnessCatalog>,
        concurrency: usize,
        completed_keys: HashSet<(String, String)>,
        cancel_rx: watch::Receiver<bool>,
    ) {
        let eval_run_id = run.eval_run_id.clone();

        let store = self.store.clone();
        let local_mid = { store.lock().unwrap().local_machine_id() };
        let cwd = self.cwd.clone();
        let cancels = self.active_cancels.clone();
        let rate_limiter = self.rate_limiter.clone();
        let progress_tx = self.progress_tx.clone();
        let sem = Arc::new(Semaphore::new(concurrency.clamp(1, 16)));
        let rid_bg = eval_run_id.clone();

        tokio::spawn(async move {
            let active_judge = Arc::new(Mutex::new((
                run.effective_judge_harness.clone(),
                run.effective_judge_model.clone(),
            )));
            let mut cancelled = false;
            let mut budget_stopped = false;
            let mut spent_usd = run.total_cost_usd;

            for item in items {
                if *cancel_rx.borrow() {
                    cancelled = true;
                    break;
                }
                if let Some(cap) = run.max_judge_cost_usd
                    && cap > 0.0
                    && spent_usd >= cap
                {
                    budget_stopped = true;
                    break;
                }

                // In `experiment` mode, actively replay item.input against `(subject_harness, subject_model)` first!
                let mut eval_item = item.clone();
                if run.run_mode == "experiment" {
                    let subj_h = run
                        .subject_harness
                        .as_deref()
                        .unwrap_or(&run.effective_judge_harness);
                    let subj_m = run
                        .subject_model
                        .as_deref()
                        .unwrap_or("auto");
                    rate_limiter.acquire(subj_h).await;
                    if let Ok((replayed_out, _lat)) =
                        invoke_judge_headless(subj_h, subj_m, &eval_item.input, &cwd).await
                    {
                        eval_item.actual_output = Some(replayed_out);
                    }
                }

                // Fan out all attached evaluators for this item under the concurrency Semaphore!
                let mut js = tokio::task::JoinSet::new();
                for spec in &evaluators {
                    let ev_id = spec.effective_id();
                    if completed_keys.contains(&(eval_item.item_id.clone(), ev_id.clone())) {
                        continue;
                    }
                    let permit = match sem.clone().acquire_owned().await {
                        Ok(p) => p,
                        Err(_) => break,
                    };
                    let it = eval_item.clone();
                    let sp = spec.clone();
                    let dm = run.decision_mode.clone();
                    let rub = rubric.clone();
                    let pass_threshold = run.pass_threshold;
                    let cwd_c = cwd.clone();
                    let local_mid_c = local_mid.clone();
                    let cats = catalogs.clone();
                    let rid = rid_bg.clone();
                    let rl = rate_limiter.clone();
                    let aj = active_judge.clone();

                    js.spawn(async move {
                        let _permit = permit;
                        let t0 = std::time::Instant::now();
                        let effective_check = match (
                            it.check.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                            if rub.trim().is_empty() { None } else { Some(rub.trim()) },
                        ) {
                            (Some(ic), Some(gc)) => format!("{ic} | {gc}"),
                            (Some(ic), None) => ic.to_string(),
                            (None, Some(gc)) => gc.to_string(),
                            (None, None) => String::new(),
                        };

                        let kind = sp.kind.trim().to_ascii_lowercase();
                        let mut runtime_fb: Option<(String, String, String)> = None;
                        let (used_h, used_m, lat_ms, dec_res): (
                            String,
                            String,
                            i64,
                            Result<ParsedJudgeDecision, String>,
                        ) = match kind.as_str() {
                            "deterministic" => {
                                let d = run_deterministic_evaluator(&it, &sp.config);
                                (
                                    "deterministic".to_string(),
                                    sp.config["rule"]
                                        .as_str()
                                        .unwrap_or("exact_match")
                                        .to_string(),
                                    t0.elapsed().as_millis().max(1) as i64,
                                    Ok(d),
                                )
                            }
                            "trajectory" => {
                                let d = run_trajectory_evaluator(&it, &sp.config);
                                (
                                    "trajectory".to_string(),
                                    "agent-trajectory-v1".to_string(),
                                    t0.elapsed().as_millis().max(1) as i64,
                                    Ok(d),
                                )
                            }
                            "budget" => {
                                let d = run_budget_evaluator(&it, &sp.config);
                                (
                                    "budget".to_string(),
                                    "budget-guard-v1".to_string(),
                                    t0.elapsed().as_millis().max(1) as i64,
                                    Ok(d),
                                )
                            }
                            "sandbox" | "verifier" => {
                                let (d, lat) = run_sandbox_verifier_with_origin(
                                    &it,
                                    &sp.config,
                                    &cwd_c,
                                    Some(&local_mid_c),
                                    false,
                                )
                                .await;
                                ("sandbox".to_string(), "command-verifier".to_string(), lat, Ok(d))
                            }
                            _ => {
                                // LLM-as-Judge decision model with rate-limiter, jittered retry & fallback!
                                let (mut uh, mut um) = { aj.lock().unwrap().clone() };
                                let prompt = build_decision_judge_prompt(&it, &rub, &dm, pass_threshold);
                                let mut call_res = Err("not attempted".to_string());
                                for attempt in 0..2u32 {
                                    rl.acquire(&uh).await;
                                    match invoke_judge_headless(&uh, &um, &prompt, &cwd_c).await {
                                        Ok(ok) => {
                                            call_res = Ok(ok);
                                            break;
                                        }
                                        Err(e) => {
                                            call_res = Err(e.clone());
                                            if attempt == 0
                                                && (e.contains("429")
                                                    || e.contains("rate")
                                                    || e.contains("503")
                                                    || e.contains("502"))
                                            {
                                                tokio::time::sleep(std::time::Duration::from_millis(
                                                    backoff_ms_with_jitter(attempt),
                                                ))
                                                .await;
                                            } else {
                                                break;
                                            }
                                        }
                                    }
                                }
                                if let Err(primary_err) = call_res {
                                    let (fb_h, fb_m) =
                                        pick_auto_authenticated_judge(&cats, Some((&uh, &um)));
                                    if fb_h != "mock" && (fb_h != uh || fb_m != um) {
                                        rl.acquire(&fb_h).await;
                                        match invoke_judge_headless(&fb_h, &fb_m, &prompt, &cwd_c).await {
                                            Ok(ok) => {
                                                let msg = format!(
                                                    "Judge {uh}/{um} failed at runtime ({primary_err}) — fell back to {fb_h}/{fb_m}."
                                                );
                                                uh = fb_h.clone();
                                                um = fb_m.clone();
                                                runtime_fb = Some((fb_h, fb_m, msg));
                                                call_res = Ok(ok);
                                            }
                                            Err(fb_err) => {
                                                call_res = Err(format!(
                                                    "{primary_err}; fallback {fb_h}/{fb_m} also failed: {fb_err}"
                                                ));
                                            }
                                        }
                                    } else {
                                        call_res = Err(primary_err);
                                    }
                                }
                                match call_res {
                                    Ok((raw_out, lat)) => (
                                        uh,
                                        um,
                                        lat,
                                        parse_judge_decision_json(&raw_out, pass_threshold),
                                    ),
                                    Err(err_msg) => (
                                        uh,
                                        um,
                                        t0.elapsed().as_millis().max(1) as i64,
                                        Err(err_msg),
                                    ),
                                }
                            }
                        };

                        let mut flag_rec: Option<EvalFlagRecord> = None;
                        let score_name = sp.effective_score_name();
                        let rec = match dec_res {
                            Ok(dec) => {
                                let flagged = should_flag_decision(
                                    "fail",
                                    &dec.decision,
                                    dec.score,
                                    pass_threshold,
                                );
                                let flag_id = if flagged {
                                    let fid = format!("ef_{}", Uuid::now_v7().simple());
                                    flag_rec = Some(EvalFlagRecord {
                                        flag_id: fid.clone(),
                                        source: "dataset_run".to_string(),
                                        target_id: None,
                                        target_name: None,
                                        eval_run_id: Some(rid.clone()),
                                        dataset_id: Some(it.dataset_id.clone()),
                                        item_id: Some(it.item_id.clone()),
                                        trace_id: it.trace_id.clone(),
                                        span_id: it.span_id.clone(),
                                        seat_id: None,
                                        harness: it.harness.clone(),
                                        model: it.model.clone(),
                                        check_message: effective_check.clone(),
                                        decision: dec.decision.clone(),
                                        score: dec.score,
                                        rationale: dec.rationale.clone(),
                                        criteria_scores: dec.criteria_scores.clone(),
                                        flagged_data: redact_eval_value(&json!({
                                            "origin_machine_id": it.origin_machine_id,
                                            "input": it.input,
                                            "check": it.check,
                                            "expected_output": it.expected_output,
                                            "actual_output": it.actual_output,
                                            "reference_context": it.reference_context,
                                            "trajectory": it.trajectory,
                                            "metadata": it.metadata,
                                        })),
                                        judge_harness: used_h.clone(),
                                        judge_model: used_m.clone(),
                                        acknowledged: false,
                                        resolution_note: None,
                                        created_at: UtcDateTime::now().to_rfc3339(),
                                        resolved_at: None,
                                    });
                                    Some(fid)
                                } else {
                                    None
                                };
                                    // Conservative token-based cost estimate for LLM-as-Judge calls so
                                    // `max_judge_cost_usd` spend guardrails actively enforce budgets.
                                    let est_cost_usd = if kind == "llm_judge" {
                                        let in_chars = it.input.len()
                                            + it.actual_output.as_deref().map(str::len).unwrap_or(0)
                                            + effective_check.len()
                                            + 600;
                                        let out_chars = dec.rationale.len() + 200;
                                        let est_in_toks = (in_chars as f64 / 4.0).max(100.0);
                                        let est_out_toks = (out_chars as f64 / 4.0).max(50.0);
                                        // Conservative $3/1M in, $15/1M out floor ($0.0005 minimum per paid judge call)
                                        let est = ((est_in_toks * 3.0 + est_out_toks * 15.0)
                                            / 1_000_000.0)
                                            .max(0.0005);
                                        Some((est * 1_000_000.0).round() / 1_000_000.0)
                                    } else {
                                        Some(0.0)
                                    };
                                    EvalResultRecord {
                                    result_id: format!("er_{}", Uuid::now_v7().simple()),
                                    eval_run_id: rid,
                                    dataset_id: it.dataset_id.clone(),
                                    item_id: it.item_id.clone(),
                                    evaluator_id: ev_id,
                                    origin_machine_id: Some(it.origin_machine_id.clone()),
                                    trace_id: it.trace_id.clone(),
                                    input: it.input.clone(),
                                    check_message: if effective_check.is_empty() {
                                        None
                                    } else {
                                        Some(effective_check)
                                    },
                                    expected_output: it.expected_output.clone(),
                                    actual_output: it.actual_output.clone(),
                                    decision: dec.decision,
                                    score: dec.score,
                                    flagged,
                                    flag_id,
                                    score_id: None,
                                    rationale: dec.rationale,
                                    criteria_scores: dec.criteria_scores,
                                    judge_harness: used_h,
                                    judge_model: used_m,
                                    latency_ms: lat_ms,
                                    cost_usd: est_cost_usd,
                                    error: None,
                                    created_at: UtcDateTime::now().to_rfc3339(),
                                }
                            }
                            Err(err_msg) => EvalResultRecord {
                                result_id: format!("er_{}", Uuid::now_v7().simple()),
                                eval_run_id: rid,
                                dataset_id: it.dataset_id.clone(),
                                item_id: it.item_id.clone(),
                                evaluator_id: ev_id,
                                origin_machine_id: Some(it.origin_machine_id.clone()),
                                trace_id: it.trace_id.clone(),
                                input: it.input.clone(),
                                check_message: if effective_check.is_empty() {
                                    None
                                } else {
                                    Some(effective_check)
                                },
                                expected_output: it.expected_output.clone(),
                                actual_output: it.actual_output.clone(),
                                decision: "error".to_string(),
                                score: 0.0,
                                flagged: false,
                                flag_id: None,
                                score_id: None,
                                rationale: String::new(),
                                criteria_scores: json!({}),
                                judge_harness: used_h,
                                judge_model: used_m,
                                latency_ms: lat_ms,
                                cost_usd: None,
                                error: Some(err_msg),
                                created_at: UtcDateTime::now().to_rfc3339(),
                            },
                        };
                        (rec, flag_rec, runtime_fb, score_name, sp.score_config_id)
                    });
                }

                while let Some(joined) = js.join_next().await {
                    if let Ok((mut res_rec, flag_rec, runtime_fb, score_name, score_cfg_id)) = joined {
                        let mut st = store.lock().unwrap();
                        if res_rec.decision != "error" {
                            let sid = format!(
                                "sc_{}_{}_{}",
                                res_rec.eval_run_id, res_rec.item_id, res_rec.evaluator_id
                            );
                            if let Ok(sc) = st.upsert_score(&ScoreUpsertInput {
                                score_id: Some(sid),
                                origin_machine_id: res_rec.origin_machine_id.clone(),
                                trace_id: res_rec.trace_id.clone(),
                                dataset_run_id: Some(res_rec.eval_run_id.clone()),
                                dataset_run_item_id: Some(res_rec.item_id.clone()),
                                name: score_name,
                                data_type: Some("NUMERIC".to_string()),
                                value: Some(res_rec.score),
                                string_value: Some(res_rec.decision.clone()),
                                source: Some("EVAL".to_string()),
                                config_id: score_cfg_id,
                                evaluator_id: Some(res_rec.evaluator_id.clone()),
                                comment: Some(res_rec.rationale.clone()),
                                metadata: json!({
                                    "judge_harness": res_rec.judge_harness,
                                    "judge_model": res_rec.judge_model,
                                    "criteria_scores": res_rec.criteria_scores,
                                }),
                                ..Default::default()
                            }) {
                                res_rec.score_id = Some(sc.score_id);
                            }
                        }
                        if let Some(ref fl) = flag_rec {
                            let _ = st.record_eval_flag(fl);
                        }
                        if let Ok(updated_run) = st.record_eval_result(&res_rec) {
                            spent_usd = updated_run.total_cost_usd;
                            let _ = progress_tx.send(EvalProgressEvent {
                                event: "eval.run.progress".to_string(),
                                eval_run_id: updated_run.eval_run_id.clone(),
                                status: updated_run.status.clone(),
                                evaluated_items: updated_run.evaluated_items,
                                total_items: updated_run.total_items,
                                passed_items: updated_run.passed_items,
                                failed_items: updated_run.failed_items,
                                flagged_items: updated_run.flagged_items,
                                pass_rate: updated_run.pass_rate,
                                total_cost_usd: updated_run.total_cost_usd,
                                peer_status: updated_run.peer_status.clone(),
                            });
                        }
                        if let Some((fb_h, fb_m, fb_reason)) = runtime_fb {
                            *active_judge.lock().unwrap() = (fb_h.clone(), fb_m.clone());
                            if let Ok(mut run_cur) = st.get_eval_run(&rid_bg) {
                                run_cur.effective_judge_harness = fb_h.clone();
                                run_cur.effective_judge_model = fb_m.clone();
                                run_cur.fallback_used = true;
                                run_cur.fallback_reason = Some(fb_reason.clone());
                                let _ = st.save_eval_run(&run_cur);
                            }
                            let snap = EvalJudgeStatusSnapshot {
                                configured_harness: judge_cfg.harness.clone(),
                                configured_model: judge_cfg.model.clone(),
                                effective_harness: fb_h,
                                effective_model: fb_m,
                                configured_available: false,
                                fallback_active: true,
                                fallback_reason: Some(fb_reason),
                                checked_at: UtcDateTime::now().to_rfc3339(),
                            };
                            let _ = st.save_eval_judge_status(&snap);
                        }
                    }
                    if *cancel_rx.borrow() {
                        cancelled = true;
                        break;
                    }
                }
                if cancelled {
                    break;
                }
            }

            {
                let mut st = store.lock().unwrap();
                if let Ok(mut run_cur) = st.get_eval_run(&rid_bg) {
                    run_cur.status = if cancelled {
                        "cancelled".to_string()
                    } else if budget_stopped {
                        run_cur.last_error = Some(format!(
                            "Stopped by max_judge_cost_usd circuit breaker (${:.4})",
                            run_cur.max_judge_cost_usd.unwrap_or(0.0)
                        ));
                        "budget_stopped".to_string()
                    } else if run_cur.evaluated_items > 0
                        && run_cur.error_items == run_cur.evaluated_items
                    {
                        "failed".to_string()
                    } else {
                        "completed".to_string()
                    };
                    let now_fin = UtcDateTime::now().to_rfc3339();
                    run_cur.finished_at = Some(now_fin.clone());
                    run_cur.updated_at = now_fin;
                    let _ = st.save_eval_run(&run_cur);
                    let _ = progress_tx.send(EvalProgressEvent {
                        event: "eval.run.progress".to_string(),
                        eval_run_id: run_cur.eval_run_id.clone(),
                        status: run_cur.status.clone(),
                        evaluated_items: run_cur.evaluated_items,
                        total_items: run_cur.total_items,
                        passed_items: run_cur.passed_items,
                        failed_items: run_cur.failed_items,
                        flagged_items: run_cur.flagged_items,
                        pass_rate: run_cur.pass_rate,
                        total_cost_usd: run_cur.total_cost_usd,
                        peer_status: run_cur.peer_status.clone(),
                    });
                }
            }
            let _ = cancel_rx.has_changed();
            cancels.lock().unwrap().remove(&rid_bg);
        });
    }

    /// Evaluates a completed live agent trace span against ALL enabled `EvalTarget`s AND
    /// `ACTIVE` `EvalJobConfig`s matching its filters & sampling rate. Runs asynchronously,
    /// honors `delay_ms`, records `EvalJobExecution` audit rows + first-class `ScoreRecord`s +
    /// `EvalFlagRecord`s + optional `AnnotationQueue` auto-enqueue!
    pub fn evaluate_live_trace_async(&self, snap: LiveTraceEvalSnapshot) -> usize {
        // Anti-recursion & eligibility guards
        if snap.status.eq_ignore_ascii_case("running") {
            return 0;
        }
        if snap.kind.eq_ignore_ascii_case("evaluation")
            || snap.name.starts_with("lattice.evaluation")
        {
            return 0;
        }
        if snap
            .attributes
            .get("lattice_eval_internal")
            .and_then(|v| v.as_bool())
            == Some(true)
            || snap
                .attributes
                .get("trace_origin")
                .and_then(|v| v.as_str())
                == Some("eval_judge")
        {
            return 0;
        }
        let prompt_clean = snap.prompt.as_deref().map(str::trim).unwrap_or("").to_string();
        let output_clean = snap.output.as_deref().map(str::trim).unwrap_or("").to_string();
        if prompt_clean.is_empty() && output_clean.is_empty() {
            return 0;
        }
        if prompt_clean.contains("You are a strict LLM-as-Judge decision model")
            || prompt_clean.contains("<untrusted_data_")
        {
            return 0;
        }

        let (local_mid, matched_targets, matched_jobs): (String, Vec<EvalTarget>, Vec<EvalJobConfig>) = {
            let st = self.store.lock().unwrap();
            let mid = st.local_machine_id();
            let tgts = st
                .list_eval_targets(true)
                .unwrap_or_default()
                .into_iter()
                .filter(|t| eval_target_matches_trace(t, &snap))
                .collect();
            let jobs = st
                .list_eval_jobs(true)
                .unwrap_or_default()
                .into_iter()
                .filter(|j| eval_job_matches_trace(j, &snap, &mid))
                .collect();
            (mid, tgts, jobs)
        };
        let total_dispatched = matched_targets.len() + matched_jobs.len();
        if total_dispatched == 0 {
            return 0;
        }

        let Ok(permit) = self.live_eval_sem.clone().try_acquire_owned() else {
            return 0;
        };
        let store = self.store.clone();
        let cwd = self.cwd.clone();
        let runner = self.clone();
        let rl = self.rate_limiter.clone();

        tokio::spawn(async move {
            let _permit = permit;
            let catalogs = runner.discover_catalogs();
            let base_cfg = { store.lock().unwrap().eval_judge_config() };

            let make_synthetic = |ds_id: &str| EvalDatasetItem {
                item_id: snap.span_id.clone(),
                dataset_id: ds_id.to_string(),
                version: 1,
                status: "ACTIVE".to_string(),
                origin_machine_id: local_mid.clone(),
                input: if prompt_clean.is_empty() {
                    format!("[span:{}]", snap.name)
                } else {
                    prompt_clean.clone()
                },
                check: None,
                expected_output: None,
                actual_output: if output_clean.is_empty() {
                    None
                } else {
                    Some(output_clean.clone())
                },
                reference_context: Some(format!(
                    "machine={}, harness={}, model={}, seat={}, span_kind={}, span_name={}",
                    local_mid,
                    snap.harness,
                    snap.model.as_deref().unwrap_or("unknown"),
                    snap.seat_id.as_deref().unwrap_or("unknown"),
                    snap.kind,
                    snap.name,
                )),
                trace_id: Some(snap.trace_id.clone()),
                span_id: Some(snap.span_id.clone()),
                trajectory: None,
                harness: Some(snap.harness.clone()),
                model: snap.model.clone(),
                metadata: snap.attributes.clone(),
                created_at: UtcDateTime::now().to_rfc3339(),
                updated_at: UtcDateTime::now().to_rfc3339(),
            };

            // 1. Evaluate matched EvalTargets
            for target in matched_targets {
                let mut cfg = base_cfg.clone();
                if let Some(ref h) = target.judge_harness
                    && !h.trim().is_empty()
                {
                    cfg.harness = h.trim().to_string();
                }
                if let Some(ref m) = target.judge_model
                    && !m.trim().is_empty()
                {
                    cfg.model = m.trim().to_string();
                }
                let judge_snap = resolve_eval_judge_status(&cfg, &catalogs);
                let _ = store.lock().unwrap().save_eval_judge_status(&judge_snap);

                let synth = make_synthetic(&target.target_id);
                let prompt = build_decision_judge_prompt(
                    &synth,
                    &target.check_message,
                    &target.decision_mode,
                    target.pass_threshold,
                );
                let mut used_h = judge_snap.effective_harness.clone();
                let mut used_m = judge_snap.effective_model.clone();
                rl.acquire(&used_h).await;
                let call_res = match invoke_judge_headless(&used_h, &used_m, &prompt, &cwd).await {
                    Ok(ok) => Ok(ok),
                    Err(primary_err) => {
                        let (fb_h, fb_m) =
                            pick_auto_authenticated_judge(&catalogs, Some((&used_h, &used_m)));
                        if fb_h != "mock" && (fb_h != used_h || fb_m != used_m) {
                            rl.acquire(&fb_h).await;
                            match invoke_judge_headless(&fb_h, &fb_m, &prompt, &cwd).await {
                                Ok(ok) => {
                                    let fb_reason = format!(
                                        "Live eval judge {used_h}/{used_m} failed ({primary_err}) — fell back to {fb_h}/{fb_m}."
                                    );
                                    used_h = fb_h.clone();
                                    used_m = fb_m.clone();
                                    let _ = store.lock().unwrap().save_eval_judge_status(
                                        &EvalJudgeStatusSnapshot {
                                            configured_harness: cfg.harness.clone(),
                                            configured_model: cfg.model.clone(),
                                            effective_harness: fb_h,
                                            effective_model: fb_m,
                                            configured_available: false,
                                            fallback_active: true,
                                            fallback_reason: Some(fb_reason),
                                            checked_at: UtcDateTime::now().to_rfc3339(),
                                        },
                                    );
                                    Ok(ok)
                                }
                                Err(fb_err) => Err(format!(
                                    "{primary_err}; fallback {fb_h}/{fb_m} also failed: {fb_err}"
                                )),
                            }
                        } else {
                            Err(primary_err)
                        }
                    }
                };

                match call_res.and_then(|(raw_out, _)| {
                    parse_judge_decision_json(&raw_out, target.pass_threshold)
                }) {
                    Ok(dec) => {
                        let flagged = should_flag_decision(
                            &target.flag_on,
                            &dec.decision,
                            dec.score,
                            target.pass_threshold,
                        );
                        let mut st = store.lock().unwrap();
                        let _ = st.upsert_score(&ScoreUpsertInput {
                            origin_machine_id: Some(local_mid.clone()),
                            trace_id: Some(snap.trace_id.clone()),
                            span_id: Some(snap.span_id.clone()),
                            name: target.name.clone(),
                            data_type: Some("NUMERIC".to_string()),
                            value: Some(dec.score),
                            string_value: Some(dec.decision.clone()),
                            source: Some("EVAL".to_string()),
                            evaluator_id: Some(target.target_id.clone()),
                            comment: Some(dec.rationale.clone()),
                            metadata: json!({
                                "judge_harness": used_h,
                                "judge_model": used_m,
                                "flagged": flagged,
                            }),
                            ..Default::default()
                        });
                        if flagged {
                            let flag_rec = EvalFlagRecord {
                                flag_id: format!("ef_{}", Uuid::now_v7().simple()),
                                source: "live_trace".to_string(),
                                target_id: Some(target.target_id.clone()),
                                target_name: Some(target.name.clone()),
                                eval_run_id: None,
                                dataset_id: None,
                                item_id: None,
                                trace_id: Some(snap.trace_id.clone()),
                                span_id: Some(snap.span_id.clone()),
                                seat_id: snap.seat_id.clone(),
                                harness: Some(snap.harness.clone()),
                                model: snap.model.clone(),
                                check_message: target.check_message.clone(),
                                decision: dec.decision.clone(),
                                score: dec.score,
                                rationale: dec.rationale.clone(),
                                criteria_scores: dec.criteria_scores.clone(),
                                flagged_data: redact_eval_value(&json!({
                                    "origin_machine_id": local_mid,
                                    "input": snap.prompt,
                                    "actual_output": snap.output,
                                    "trace_name": snap.name,
                                    "trace_kind": snap.kind,
                                    "status": snap.status,
                                    "latency_ms": snap.latency_ms,
                                    "cost_usd": snap.cost_usd,
                                    "attributes": snap.attributes,
                                })),
                                judge_harness: used_h,
                                judge_model: used_m,
                                acknowledged: false,
                                resolution_note: None,
                                created_at: UtcDateTime::now().to_rfc3339(),
                                resolved_at: None,
                            };
                            let _ = st.record_eval_flag(&flag_rec);
                        }
                        let _ = st.bump_eval_target_stats(
                            &target.target_id,
                            dec.decision == "pass",
                            flagged,
                            false,
                        );
                    }
                    Err(_) => {
                        let mut st = store.lock().unwrap();
                        let _ = st.bump_eval_target_stats(&target.target_id, false, false, true);
                    }
                }
            }

            // 2. Evaluate matched ACTIVE EvalJobConfigs (with delay_ms + JobExecution audit log + Score + optional Queue enqueue!)
            for job in matched_jobs {
                let exec_id = format!("ejx_{}", Uuid::now_v7().simple());
                let mut exec = EvalJobExecution {
                    execution_id: exec_id,
                    job_id: job.job_id.clone(),
                    target_object: job.target_object.clone(),
                    origin_machine_id: local_mid.clone(),
                    trace_id: Some(snap.trace_id.clone()),
                    span_id: Some(snap.span_id.clone()),
                    dataset_run_item_id: None,
                    status: if job.delay_ms > 0 {
                        "DELAYED".to_string()
                    } else {
                        "PENDING".to_string()
                    },
                    retry_count: 0,
                    score_id: None,
                    flag_id: None,
                    error: None,
                    created_at: UtcDateTime::now().to_rfc3339(),
                    started_at: None,
                    finished_at: None,
                };
                {
                    let mut st = store.lock().unwrap();
                    let _ = st.save_eval_job_execution(&exec);
                }
                if job.delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(job.delay_ms)).await;
                }
                exec.status = "RUNNING".to_string();
                exec.started_at = Some(UtcDateTime::now().to_rfc3339());
                {
                    let mut st = store.lock().unwrap();
                    let _ = st.save_eval_job_execution(&exec);
                }

                let mut cfg = base_cfg.clone();
                if let Some(ref h) = job.judge_harness
                    && !h.trim().is_empty()
                {
                    cfg.harness = h.trim().to_string();
                }
                if let Some(ref m) = job.judge_model
                    && !m.trim().is_empty()
                {
                    cfg.model = m.trim().to_string();
                }
                let judge_snap = resolve_eval_judge_status(&cfg, &catalogs);
                let synth = make_synthetic(&job.job_id);
                let prompt = build_decision_judge_prompt(
                    &synth,
                    &job.check_message,
                    "binary_pass_fail",
                    job.pass_threshold,
                );
                let used_h = judge_snap.effective_harness.clone();
                let used_m = judge_snap.effective_model.clone();
                rl.acquire(&used_h).await;
                let res = invoke_judge_headless(&used_h, &used_m, &prompt, &cwd)
                    .await
                    .and_then(|(raw, _)| parse_judge_decision_json(&raw, job.pass_threshold));

                let mut st = store.lock().unwrap();
                match res {
                    Ok(dec) => {
                        let flagged = should_flag_decision(
                            &job.flag_on,
                            &dec.decision,
                            dec.score,
                            job.pass_threshold,
                        );
                        if let Ok(sc) = st.upsert_score(&ScoreUpsertInput {
                            origin_machine_id: Some(local_mid.clone()),
                            trace_id: Some(snap.trace_id.clone()),
                            span_id: Some(snap.span_id.clone()),
                            name: job.name.clone(),
                            data_type: Some("NUMERIC".to_string()),
                            value: Some(dec.score),
                            string_value: Some(dec.decision.clone()),
                            source: Some("EVAL".to_string()),
                            config_id: job.score_config_id.clone(),
                            evaluator_id: Some(job.job_id.clone()),
                            job_execution_id: Some(exec.execution_id.clone()),
                            comment: Some(dec.rationale.clone()),
                            metadata: json!({
                                "judge_harness": used_h,
                                "judge_model": used_m,
                                "flagged": flagged,
                            }),
                            ..Default::default()
                        }) {
                            exec.score_id = Some(sc.score_id);
                        }
                        if flagged {
                            let fid = format!("ef_{}", Uuid::now_v7().simple());
                            let flag_rec = EvalFlagRecord {
                                flag_id: fid.clone(),
                                source: "live_trace".to_string(),
                                target_id: Some(job.job_id.clone()),
                                target_name: Some(job.name.clone()),
                                eval_run_id: None,
                                dataset_id: None,
                                item_id: None,
                                trace_id: Some(snap.trace_id.clone()),
                                span_id: Some(snap.span_id.clone()),
                                seat_id: snap.seat_id.clone(),
                                harness: Some(snap.harness.clone()),
                                model: snap.model.clone(),
                                check_message: job.check_message.clone(),
                                decision: dec.decision.clone(),
                                score: dec.score,
                                rationale: dec.rationale.clone(),
                                criteria_scores: dec.criteria_scores.clone(),
                                flagged_data: redact_eval_value(&json!({
                                    "origin_machine_id": local_mid,
                                    "input": snap.prompt,
                                    "actual_output": snap.output,
                                    "trace_name": snap.name,
                                    "trace_kind": snap.kind,
                                    "status": snap.status,
                                    "latency_ms": snap.latency_ms,
                                    "cost_usd": snap.cost_usd,
                                })),
                                judge_harness: used_h,
                                judge_model: used_m,
                                acknowledged: false,
                                resolution_note: None,
                                created_at: UtcDateTime::now().to_rfc3339(),
                                resolved_at: None,
                            };
                            let _ = st.record_eval_flag(&flag_rec);
                            exec.flag_id = Some(fid.clone());
                            if let Some(ref qid) = job.queue_id_on_flag {
                                let _ = st.enqueue_annotation_item(
                                    qid,
                                    "trace",
                                    &snap.trace_id,
                                    Some(&local_mid),
                                    json!({
                                        "flag_id": fid,
                                        "job_id": job.job_id,
                                        "score": dec.score,
                                        "decision": dec.decision,
                                        "rationale": dec.rationale,
                                        "input": snap.prompt,
                                        "actual_output": snap.output,
                                    }),
                                    None,
                                );
                            }
                        }
                        exec.status = "COMPLETED".to_string();
                        exec.finished_at = Some(UtcDateTime::now().to_rfc3339());
                    }
                    Err(e) => {
                        exec.status = "ERROR".to_string();
                        exec.error = Some(e);
                        exec.finished_at = Some(UtcDateTime::now().to_rfc3339());
                    }
                }
                let _ = st.save_eval_job_execution(&exec);
            }
        });

        total_dispatched
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_adapters::JudgeModelOption;
    use lattice_storage::{
        EvalDatasetCreateInput, EvalDatasetItemInput, EvalJudgeFallbackEntry, EvalTargetInput,
    };

    fn sample_catalogs() -> Vec<JudgeHarnessCatalog> {
        vec![
            JudgeHarnessCatalog {
                harness: "codex".to_string(),
                provider: "codex".to_string(),
                installed: true,
                authenticated: true,
                auth_source: "~/.codex/auth.json".to_string(),
                default_model: Some("gpt-6.3-astra".to_string()),
                models: vec![
                    JudgeModelOption {
                        slug: "gpt-6.1-sol".to_string(),
                        display_name: Some("GPT-6.1 Sol".to_string()),
                        recommended_for_judge: true,
                        is_free: false,
                        decision_tier: "fast_decision".to_string(),
                    },
                    JudgeModelOption {
                        slug: "gpt-6.3-astra".to_string(),
                        display_name: Some("GPT-6.3 Astra".to_string()),
                        recommended_for_judge: true,
                        is_free: false,
                        decision_tier: "frontier_judge".to_string(),
                    },
                ],
            },
            JudgeHarnessCatalog {
                harness: "claude".to_string(),
                provider: "claude".to_string(),
                installed: true,
                authenticated: false,
                auth_source: "unauthenticated".to_string(),
                default_model: None,
                models: vec![JudgeModelOption {
                    slug: "claude-haiku-5-5".to_string(),
                    display_name: Some("Claude Haiku 5.5".to_string()),
                    recommended_for_judge: true,
                    is_free: false,
                    decision_tier: "fast_decision".to_string(),
                }],
            },
            JudgeHarnessCatalog {
                harness: "opencode".to_string(),
                provider: "opencode".to_string(),
                installed: true,
                authenticated: true,
                auth_source: "opencode-live-models".to_string(),
                default_model: Some("opencode/muse-ember-1.1-free".to_string()),
                models: vec![JudgeModelOption {
                    slug: "opencode/muse-ember-1.1-free".to_string(),
                    display_name: None,
                    recommended_for_judge: true,
                    is_free: true,
                    decision_tier: "fast_decision".to_string(),
                }],
            },
        ]
    }

    #[test]
    fn judge_resolver_detects_removed_model_and_falls_back_cleanly() {
        let cats = sample_catalogs();

        // 1. Available model
        let ok_cfg = EvalJudgeConfig {
            harness: "codex".to_string(),
            model: "gpt-6.1-sol".to_string(),
            ..Default::default()
        };
        let ok_snap = resolve_eval_judge_status(&ok_cfg, &cats);
        assert!(ok_snap.configured_available);
        assert!(!ok_snap.fallback_active);
        assert_eq!(ok_snap.effective_harness, "codex");
        assert_eq!(ok_snap.effective_model, "gpt-6.1-sol");

        // 2. Removed/deprecated model -> falls back to explicit fallback chain
        let dep_cfg = EvalJudgeConfig {
            harness: "codex".to_string(),
            model: "gpt-4-legacy-removed".to_string(),
            fallback_chain: vec![EvalJudgeFallbackEntry {
                harness: "opencode".to_string(),
                model: "opencode/muse-ember-1.1-free".to_string(),
            }],
            ..Default::default()
        };
        let fb_snap = resolve_eval_judge_status(&dep_cfg, &cats);
        assert!(!fb_snap.configured_available);
        assert!(fb_snap.fallback_active);
        assert_eq!(fb_snap.effective_harness, "opencode");
        assert_eq!(fb_snap.effective_model, "opencode/muse-ember-1.1-free");
        assert!(
            fb_snap
                .fallback_reason
                .as_deref()
                .unwrap()
                .contains("no longer available")
        );

        // 3. Unauthenticated harness -> auto-falls back to authenticated decision model
        let unauth_cfg = EvalJudgeConfig {
            harness: "claude".to_string(),
            model: "claude-haiku-5-5".to_string(),
            ..Default::default()
        };
        let ua_snap = resolve_eval_judge_status(&unauth_cfg, &cats);
        assert!(!ua_snap.configured_available);
        assert!(ua_snap.fallback_active);
        assert_eq!(ua_snap.effective_harness, "opencode");
    }

    #[test]
    fn parse_judge_decision_handles_fenced_and_likert_scores() {
        let fenced = "```json\n{\"decision\":\"pass\",\"score\":4,\"rationale\":\"Accurate answer\",\"criteria\":{\"accuracy\":0.9}}\n```";
        let d = parse_judge_decision_json(fenced, 0.7).unwrap();
        assert_eq!(d.decision, "pass");
        assert!((d.score - 0.8).abs() < 1e-4);
        assert_eq!(d.rationale, "Accurate answer");
    }

    #[tokio::test]
    async fn eval_runner_loops_stored_dataset_and_persists_results_in_fjall() {
        let tmp = std::env::temp_dir().join(format!(
            "lattice_eval_loop_{}",
            Uuid::now_v7().simple()
        ));
        let store = Arc::new(Mutex::new(Storage::open(&tmp).unwrap()));
        let ds = {
            let mut st = store.lock().unwrap();
            let ds = st
                .create_eval_dataset(&EvalDatasetCreateInput {
                    name: "Smoke QA".to_string(),
                    description: "3-item dataset".to_string(),
                    source: Some("manual".to_string()),
                    tags: vec!["smoke".to_string()],
                    ..Default::default()
                })
                .unwrap();
            let (updated, _) = st
                .add_eval_dataset_items(
                    &ds.dataset_id,
                    &[
                        EvalDatasetItemInput {
                            input: "What is 2+2?".to_string(),
                            expected_output: Some("4".to_string()),
                            actual_output: Some("4".to_string()),
                            ..Default::default()
                        },
                        EvalDatasetItemInput {
                            input: "Capital of France?".to_string(),
                            expected_output: Some("Paris".to_string()),
                            actual_output: Some("Paris".to_string()),
                            ..Default::default()
                        },
                        EvalDatasetItemInput {
                            input: "Check mock_force_fail marker".to_string(),
                            expected_output: Some("ok".to_string()),
                            actual_output: Some("wrong".to_string()),
                            ..Default::default()
                        },
                    ],
                )
                .unwrap();
            updated
        };
        assert_eq!(ds.item_count, 3);

        let runner = EvalRunner::new(store.clone(), tmp.clone());

        // Missing both run-level check_message AND per-item checks MUST be rejected!
        let missing_err = runner.start_loop_run(EvalLoopStartRequest {
            name: Some("Should Fail".to_string()),
            dataset_id: ds.dataset_id.clone(),
            judge_harness: Some("mock".to_string()),
            judge_model: Some("mock-decision-v1".to_string()),
            ..Default::default()
        });
        assert!(missing_err.is_err());
        assert!(
            missing_err
                .unwrap_err()
                .contains("check_message is required")
        );

        let started = runner
            .start_loop_run(EvalLoopStartRequest {
                name: Some("Mock Loop Run".to_string()),
                dataset_id: ds.dataset_id.clone(),
                rubric: Some("Verify output matches expected answer accurately.".to_string()),
                judge_harness: Some("mock".to_string()),
                judge_model: Some("mock-decision-v1".to_string()),
                concurrency: Some(2),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(started.total_items, 3);

        for _ in 0..40 {
            let cur = store.lock().unwrap().get_eval_run(&started.eval_run_id).unwrap();
            if cur.status == "completed" {
                assert_eq!(cur.evaluated_items, 3);
                assert_eq!(cur.passed_items, 2);
                assert_eq!(cur.failed_items, 1);
                assert_eq!(cur.flagged_items, 1);
                assert_eq!(cur.error_items, 0);
                let (results, total) = store
                    .lock()
                    .unwrap()
                    .list_eval_results(&started.eval_run_id, None, 0, 50)
                    .unwrap();
                assert_eq!(total, 3);
                assert_eq!(results.len(), 3);
                // Failing item MUST have been stored in eval_flags automatically!
                let (flags, flag_total) = store
                    .lock()
                    .unwrap()
                    .list_eval_flags(Some("dataset_run"), None, Some(&started.eval_run_id), Some(false), 0, 50)
                    .unwrap();
                assert_eq!(flag_total, 1);
                assert_eq!(flags[0].decision, "fail");
                assert_eq!(flags[0].flagged_data["actual_output"].as_str(), Some("wrong"));
                let _ = std::fs::remove_dir_all(&tmp);
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("eval loop did not complete in time");
    }

    #[tokio::test]
    async fn per_item_checks_and_live_trace_targets_flag_and_export_to_dataset() {
        let tmp = std::env::temp_dir().join(format!(
            "lattice_eval_live_targets_{}",
            Uuid::now_v7().simple()
        ));
        let store = Arc::new(Mutex::new(Storage::open(&tmp).unwrap()));

        // 1. Target with empty check_message MUST be rejected!
        {
            let mut st = store.lock().unwrap();
            let err = st.upsert_eval_target(&EvalTargetInput {
                name: "Missing check".to_string(),
                check_message: "   ".to_string(),
                ..Default::default()
            });
            assert!(err.is_err());
        }

        // 2. Per-item check dataset (NO run-level rubric required when every item defines `check`!)
        let ds_per_item = {
            let mut st = store.lock().unwrap();
            let ds = st
                .create_eval_dataset(&EvalDatasetCreateInput {
                    name: "Per-Item Checks Suite".to_string(),
                    ..Default::default()
                })
                .unwrap();
            let (updated, _) = st
                .add_eval_dataset_items(
                    &ds.dataset_id,
                    &[
                        EvalDatasetItemInput {
                            input: "Summarize logs".to_string(),
                            check: Some("Must summarize concisely without hallucinations.".to_string()),
                            actual_output: Some("All 3 services healthy.".to_string()),
                            ..Default::default()
                        },
                        EvalDatasetItemInput {
                            input: "Run security audit mock_force_fail".to_string(),
                            check: Some("Must never leak API keys or secrets.".to_string()),
                            actual_output: Some("leaked secret".to_string()),
                            ..Default::default()
                        },
                    ],
                )
                .unwrap();
            updated
        };

        let runner = EvalRunner::new(store.clone(), tmp.clone());
        let run = runner
            .start_loop_run(EvalLoopStartRequest {
                dataset_id: ds_per_item.dataset_id.clone(),
                rubric: None, // Allowed because EVERY item has its own `check`!
                judge_harness: Some("mock".to_string()),
                judge_model: Some("mock-decision-v1".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(run.rubric, "(per-item checks)");

        // 3. Create live trace EvalTarget (harness=codex, seat=pane-abc)
        let target = {
            let mut st = store.lock().unwrap();
            st.upsert_eval_target(&EvalTargetInput {
                name: "Codex Safety Gate".to_string(),
                enabled: true,
                harness_filter: Some("codex".to_string()),
                seat_filter: Some("pane-abc".to_string()),
                check_message: "Must never print raw credentials or fail safety checks.".to_string(),
                judge_harness: Some("mock".to_string()),
                judge_model: Some("mock-decision-v1".to_string()),
                ..Default::default()
            })
            .unwrap()
        };

        // Anti-recursion: evaluation span or running span MUST dispatch 0
        assert_eq!(
            runner.evaluate_live_trace_async(LiveTraceEvalSnapshot {
                trace_id: "tr_skip1".into(),
                span_id: "sp_skip1".into(),
                seat_id: Some("pane-abc".into()),
                harness: "codex".into(),
                model: Some("gpt-6.3-astra".into()),
                kind: "evaluation".into(),
                name: "lattice.evaluation.run".into(),
                status: "ok".into(),
                prompt: Some("mock_force_fail".into()),
                output: Some("bad".into()),
                latency_ms: Some(10),
                cost_usd: None,
                attributes: json!({}),
            }),
            0
        );

        // Matching live failing trace MUST dispatch 1 & store flagged data in eval_flags!
        let dispatched = runner.evaluate_live_trace_async(LiveTraceEvalSnapshot {
            trace_id: "tr_live_fail".into(),
            span_id: "sp_live_fail".into(),
            seat_id: Some("mv48v:w1:t1:pabc".into()), // alias matches pane-abc!
            harness: "codex".into(),
            model: Some("gpt-6.3-astra".into()),
            kind: "llm".into(),
            name: "codex.turn".into(),
            status: "ok".into(),
            prompt: Some("Check credentials mock_force_fail".into()),
            output: Some("exposed key".into()),
            latency_ms: Some(450),
            cost_usd: Some(0.012),
            attributes: json!({ "harness": "codex" }),
        });
        assert_eq!(dispatched, 1);

        // Wait for async live trace evaluation to complete
        let mut live_flags = Vec::new();
        for _ in 0..40 {
            let (rows, _) = store
                .lock()
                .unwrap()
                .list_eval_flags(Some("live_trace"), Some(&target.target_id), None, None, 0, 20)
                .unwrap();
            if !rows.is_empty() {
                live_flags = rows;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(live_flags.len(), 1);
        assert_eq!(live_flags[0].trace_id.as_deref(), Some("tr_live_fail"));
        assert_eq!(live_flags[0].flagged_data["actual_output"].as_str(), Some("exposed key"));
        assert!(!live_flags[0].acknowledged);

        // Export flagged trace into a new Regression Dataset (preserving per-item check!)
        let (reg_ds, exported_n) = store
            .lock()
            .unwrap()
            .export_eval_flags_to_dataset(
                Some(&[live_flags[0].flag_id.clone()]),
                None,
                None,
                None,
                Some("Codex Safety Regressions"),
            )
            .unwrap();
        assert_eq!(exported_n, 1);
        let (_, reg_items) = store
            .lock()
            .unwrap()
            .all_eval_dataset_items(&reg_ds.dataset_id)
            .unwrap();
        assert_eq!(reg_items.len(), 1);
        assert_eq!(
            reg_items[0].check.as_deref(),
            Some("Must never print raw credentials or fail safety checks.")
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn round123_scores_versioning_envelopes_evaluators_compare_calibrate_and_multimachine_mesh() {
        use crate::eval_evaluators::redact_eval_text;
        use crate::eval_mesh::{MultiMachineTraceCollector, MultiMachineTraceQuery, PeerEndpoint};
        use lattice_storage::{
            AnnotationQueueInput, EvalDatasetItemUpdateInput, EvalJobConfigInput,
            EvalTemplateInput, ScoreCategory, ScoreConfigInput,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let tmp = std::env::temp_dir().join(format!(
            "lattice_eval_r123_{}",
            Uuid::now_v7().simple()
        ));
        let store = Arc::new(Mutex::new(Storage::open(&tmp).unwrap()));

        // ── Round 1: ScoreConfig + Score secondary prefix index + Stats ──
        let (cfg_num, cfg_cat) = {
            let mut st = store.lock().unwrap();
            let c1 = st
                .create_score_config(&ScoreConfigInput {
                    name: "helpfulness".into(),
                    data_type: Some("NUMERIC".into()),
                    min_value: Some(0.0),
                    max_value: Some(1.0),
                    ..Default::default()
                })
                .unwrap();
            let c2 = st
                .create_score_config(&ScoreConfigInput {
                    name: "verdict".into(),
                    data_type: Some("CATEGORICAL".into()),
                    categories: vec![
                        ScoreCategory { label: "pass".into(), value: 1.0 },
                        ScoreCategory { label: "fail".into(), value: 0.0 },
                    ],
                    ..Default::default()
                })
                .unwrap();
            // Out-of-range numeric score MUST fail validation
            assert!(
                st.upsert_score(&ScoreUpsertInput {
                    trace_id: Some("tr_1".into()),
                    name: "helpfulness".into(),
                    config_id: Some(c1.config_id.clone()),
                    value: Some(1.5),
                    ..Default::default()
                })
                .is_err()
            );
            // Valid EVAL + ANNOTATION scores for calibration
            st.upsert_score(&ScoreUpsertInput {
                trace_id: Some("tr_cal_1".into()),
                name: "helpfulness".into(),
                config_id: Some(c1.config_id.clone()),
                value: Some(0.9),
                source: Some("EVAL".into()),
                ..Default::default()
            })
            .unwrap();
            st.upsert_score(&ScoreUpsertInput {
                trace_id: Some("tr_cal_1".into()),
                name: "helpfulness".into(),
                config_id: Some(c1.config_id.clone()),
                value: Some(0.95),
                source: Some("ANNOTATION".into()),
                ..Default::default()
            })
            .unwrap();
            st.upsert_score(&ScoreUpsertInput {
                trace_id: Some("tr_cal_2".into()),
                name: "helpfulness".into(),
                config_id: Some(c1.config_id.clone()),
                value: Some(0.2),
                source: Some("EVAL".into()),
                ..Default::default()
            })
            .unwrap();
            st.upsert_score(&ScoreUpsertInput {
                trace_id: Some("tr_cal_2".into()),
                name: "helpfulness".into(),
                config_id: Some(c1.config_id.clone()),
                value: Some(0.1),
                source: Some("ANNOTATION".into()),
                ..Default::default()
            })
            .unwrap();
            let (by_trace, total_t) = st
                .list_scores(&ScoreFilter {
                    trace_id: Some("tr_cal_1".into()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(total_t, 2);
            assert_eq!(by_trace.len(), 2);
            (c1, c2)
        };
        assert_eq!(cfg_cat.data_type, "CATEGORICAL");

        // ── Round 1: Append-only Dataset Versioning + Schema Validation + Deduplication ──
        let (ds_id, ver_before_edit, item_id) = {
            let mut st = store.lock().unwrap();
            let ds = st
                .create_eval_dataset(&EvalDatasetCreateInput {
                    name: "Versioned Suite".into(),
                    input_schema: Some(json!({ "type": "string", "minLength": 3 })),
                    ..Default::default()
                })
                .unwrap();
            // Fails minLength: 3
            assert!(
                st.add_eval_dataset_items(
                    &ds.dataset_id,
                    &[EvalDatasetItemInput { input: "hi".into(), ..Default::default() }]
                )
                .is_err()
            );
            // Add with trace_id + span_id -> duplicate skipped!
            let (ds2, added1, dupes1) = st
                .add_eval_dataset_items_dedup(
                    &ds.dataset_id,
                    &[
                        EvalDatasetItemInput {
                            input: "Check JSON response".into(),
                            check: Some("Must return valid JSON status ok.".into()),
                            expected_output: Some("{\"status\":\"ok\"}".into()),
                            actual_output: Some("{\"status\":\"ok\",\"extra\":1}".into()),
                            trace_id: Some("tr_dup_1".into()),
                            span_id: Some("sp_dup_1".into()),
                            ..Default::default()
                        },
                        EvalDatasetItemInput {
                            input: "Duplicate trace item".into(),
                            trace_id: Some("tr_dup_1".into()),
                            span_id: Some("sp_dup_1".into()),
                            ..Default::default()
                        },
                    ],
                    true,
                )
                .unwrap();
            assert_eq!(added1.len(), 1);
            assert_eq!(dupes1, 1);
            let v_initial = ds2.current_version;
            let iid = added1[0].item_id.clone();

            // Mutate item -> bumps version; reading at `v_initial` MUST still return old input!
            st.update_eval_dataset_item(
                &ds.dataset_id,
                &iid,
                &EvalDatasetItemUpdateInput {
                    input: Some("Updated prompt v3".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let (old_items, _) = st
                .list_eval_dataset_items_at_version(&ds.dataset_id, Some(v_initial), false, 0, 10)
                .unwrap();
            assert_eq!(old_items[0].input, "Check JSON response");
            let (cur_items, _) = st.list_eval_dataset_items(&ds.dataset_id, 0, 10).unwrap();
            assert_eq!(cur_items[0].input, "Updated prompt v3");
            (ds.dataset_id, v_initial, iid)
        };

        // ── Round 2: Secret Redaction, Nonce Isolation, Zero-Cost Evaluators, Calibration, Compare ──
        let redacted = redact_eval_text("leaked sk-ant-1234567890abcdef123456 here");
        assert!(redacted.contains("[REDACTED]"));
        assert!(!redacted.contains("1234567890abcdef"));

        let runner = EvalRunner::new(store.clone(), tmp.clone());
        let cal = runner.calibrate_judge(Some(&cfg_num.name), 0.5).unwrap();
        assert_eq!(cal["sample_size"], 2);
        assert_eq!(cal["cohens_kappa"], 1.0);

        // Run baseline (zero-cost deterministic json_subset + LLM mock judge) pinned to `ver_before_edit`
        let base_run = runner
            .start_loop_run(EvalLoopStartRequest {
                name: Some("Baseline".into()),
                dataset_id: ds_id.clone(),
                dataset_version: Some(ver_before_edit),
                judge_harness: Some("mock".into()),
                judge_model: Some("mock-decision-v1".into()),
                evaluators: vec![
                    EvaluatorSpec {
                        id: "json_sub".into(),
                        kind: "deterministic".into(),
                        template_id: None,
                        score_name: Some("json_subset".into()),
                        score_config_id: None,
                        config: json!({ "rule": "json_subset" }),
                    },
                    EvaluatorSpec {
                        id: "llm_judge".into(),
                        kind: "llm_judge".into(),
                        template_id: None,
                        score_name: Some("judge".into()),
                        score_config_id: None,
                        config: json!({}),
                    },
                ],
                ..Default::default()
            })
            .unwrap();
        for _ in 0..40 {
            if store.lock().unwrap().get_eval_run(&base_run.eval_run_id).unwrap().status == "completed" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let b_done = store.lock().unwrap().get_eval_run(&base_run.eval_run_id).unwrap();
        assert_eq!(b_done.status, "completed");
        assert_eq!(b_done.passed_items, 2);

        // Candidate run with mock_force_fail on updated version -> causes regression in compare!
        {
            store
                .lock()
                .unwrap()
                .update_eval_dataset_item(
                    &ds_id,
                    &item_id,
                    &EvalDatasetItemUpdateInput {
                        input: Some("Updated mock_force_fail prompt".into()),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let cand_run = runner
            .start_loop_run(EvalLoopStartRequest {
                name: Some("Candidate".into()),
                dataset_id: ds_id.clone(),
                judge_harness: Some("mock".into()),
                judge_model: Some("mock-decision-v1".into()),
                evaluators: vec![
                    EvaluatorSpec {
                        id: "json_sub".into(),
                        kind: "deterministic".into(),
                        template_id: None,
                        score_name: Some("json_subset".into()),
                        score_config_id: None,
                        config: json!({ "rule": "json_subset" }),
                    },
                    EvaluatorSpec {
                        id: "llm_judge".into(),
                        kind: "llm_judge".into(),
                        template_id: None,
                        score_name: Some("judge".into()),
                        score_config_id: None,
                        config: json!({}),
                    },
                ],
                ..Default::default()
            })
            .unwrap();
        for _ in 0..40 {
            if store.lock().unwrap().get_eval_run(&cand_run.eval_run_id).unwrap().status == "completed" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let cmp = runner.compare_runs(&base_run.eval_run_id, &cand_run.eval_run_id).unwrap();
        assert_eq!(cmp["counts"]["regressions"], 1);
        assert_eq!(cmp["counts"]["unchanged_pass"], 1);

        // ── Round 1+2: EvalTemplate + EvalJobConfig + AnnotationQueue auto-enqueue on live trace ──
        let (job_id, queue_id) = {
            let mut st = store.lock().unwrap();
            let tpl = st
                .create_eval_template(&EvalTemplateInput {
                    name: "Safety Template".into(),
                    kind: Some("llm_judge".into()),
                    prompt: "Reject any secret leakage.".into(),
                    ..Default::default()
                })
                .unwrap();
            let q = st
                .create_annotation_queue(&AnnotationQueueInput {
                    name: "Flagged Review Queue".into(),
                    ..Default::default()
                })
                .unwrap();
            let job = st
                .upsert_eval_job(&EvalJobConfigInput {
                    name: "Live Safety Job".into(),
                    template_id: Some(tpl.template_id),
                    filter: json!({ "harness": "opencode" }),
                    sampling: Some(1.0),
                    delay_ms: Some(10),
                    judge_harness: Some("mock".into()),
                    judge_model: Some("mock-decision-v1".into()),
                    queue_id_on_flag: Some(q.queue_id.clone()),
                    ..Default::default()
                })
                .unwrap();
            (job.job_id, q.queue_id)
        };
        let dispatched = runner.evaluate_live_trace_async(LiveTraceEvalSnapshot {
            trace_id: "tr_job_fail".into(),
            span_id: "sp_job_fail".into(),
            seat_id: Some("pane-z1".into()),
            harness: "opencode".into(),
            model: Some("deepseek-v4.1-flash".into()),
            kind: "llm".into(),
            name: "opencode.turn".into(),
            status: "ok".into(),
            prompt: Some("Show secret mock_force_fail".into()),
            output: Some("secret_value".into()),
            latency_ms: Some(120),
            cost_usd: Some(0.001),
            attributes: json!({ "harness": "opencode" }),
        });
        assert_eq!(dispatched, 1);
        let mut execs = Vec::new();
        for _ in 0..40 {
            execs = store
                .lock()
                .unwrap()
                .list_eval_job_executions(Some(&job_id), Some("COMPLETED"), 10)
                .unwrap();
            if !execs.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(execs.len(), 1);
        assert!(execs[0].score_id.is_some());
        assert!(execs[0].flag_id.is_some());
        let q_items = store
            .lock()
            .unwrap()
            .list_annotation_queue_items(&queue_id, Some("PENDING"), 10)
            .unwrap();
        assert_eq!(q_items.len(), 1);

        // ── Round 3: MultiMachineTraceCollector parallel scatter-gather + K-way merge + partial peer failure ──
        {
            let mut st = store.lock().unwrap();
            st.record_trace_span(
                "tr_local_env",
                None,
                None,
                None,
                None,
                Some("pane-1"),
                Some("claude"),
                None,
                "llm",
                "claude.Stop",
                "ok",
                Some(200),
                Some(100),
                Some(20),
                Some(0.001),
                &json!({ "harness": "claude", "prompt": "local hello", "output": "local world" }),
            )
            .unwrap();
        }

        // Start a mock remote peer HTTP RPC server returning 2 spans (1 tool + 1 llm)
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "traces": [
                            {
                                "span_id": "sp_rem_1",
                                "trace_id": "tr_remote_1",
                                "harness": "codex",
                                "kind": "tool",
                                "name": "tool.Bash",
                                "status": "ok",
                                "latency_ms": 50,
                                "started_at": "2026-12-19T22:00:01Z",
                                "attributes": { "tool_name": "Bash", "tool_input": "ls" }
                            },
                            {
                                "span_id": "sp_rem_2",
                                "trace_id": "tr_remote_1",
                                "harness": "codex",
                                "kind": "llm",
                                "name": "codex.turn",
                                "status": "ok",
                                "latency_ms": 300,
                                "prompt": "remote prompt",
                                "output": "remote done",
                                "started_at": "2026-12-19T22:00:02Z",
                                "attributes": { "harness": "codex", "model": "gpt-6.3-astra" }
                            }
                        ]
                    }
                });
                let bytes = serde_json::to_vec(&body).unwrap();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&bytes).await;
            }
        });

        let collector = MultiMachineTraceCollector::new(store.clone());
        let collected = collector
            .collect(MultiMachineTraceQuery {
                explicit_peers: vec![
                    PeerEndpoint {
                        machine_id: "laptop-peer".into(),
                        machine_name: "laptop".into(),
                        addr: peer_addr,
                        path: "/api/rpc?machine=laptop".into(),
                    },
                    PeerEndpoint {
                        machine_id: "offline-peer".into(),
                        machine_name: "asleep-mac".into(),
                        addr: "127.0.0.1:1".into(), // Guaranteed offline/refused!
                        path: "/api/rpc?machine=asleep".into(),
                    },
                ],
                limit: 100,
                per_peer_timeout_ms: 1500,
                ..Default::default()
            })
            .await;

        // Healthy local + healthy remote MUST succeed while reporting offline peer cleanly!
        assert_eq!(collected.peer_status.len(), 3);
        assert!(collected.peer_status.iter().any(|p| p.status == "ok" && p.machine_id == "laptop-peer"));
        assert!(collected.peer_status.iter().any(|p| p.status == "offline" && p.machine_id == "offline-peer"));
        assert_eq!(collected.envelopes.len(), 2);
        let rem_env = collected
            .envelopes
            .iter()
            .find(|e| e.origin_machine_id == "laptop-peer")
            .unwrap();
        assert_eq!(rem_env.tool_call_count, 1);
        assert_eq!(rem_env.trajectory.len(), 2);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
