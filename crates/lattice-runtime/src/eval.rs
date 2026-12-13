use lattice_core::validate::SchemaRegistry;
use lattice_storage::{Storage, StorageError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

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
