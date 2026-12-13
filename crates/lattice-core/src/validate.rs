use std::collections::{HashMap, HashSet};

use jsonschema::Validator;
use serde_json::Value;
use thiserror::Error;

pub const AGENT_BUNDLE_V1_SCHEMA: &str =
    include_str!("../../../documentation/reference/schemas/agent-bundle.v1.schema.json");
pub const GLOBAL_CONFIG_V1_SCHEMA: &str =
    include_str!("../../../documentation/reference/schemas/global-config.v1.schema.json");
pub const EVALUATION_POLICY_V1_SCHEMA: &str =
    include_str!("../../../documentation/reference/schemas/evaluation-policy.v1.schema.json");
pub const SOCKET_MESSAGE_V1_SCHEMA: &str =
    include_str!("../../../documentation/reference/schemas/socket-message.v1.schema.json");

#[derive(Debug, Error)]
pub enum ValidationError {
    #[error("YAML 1.2 parse error: {0}")]
    YamlParse(String),
    #[error("validation failed ({} error(s)):\n{}", .0.len(), .0.join("\n"))]
    Invalid(Vec<String>),
}

/// Strictly parses YAML using YAML 1.2 Core Schema (`strict_booleans = true` per ADR-0010).
pub fn parse_yaml_1_2(src: &str) -> Result<Value, ValidationError> {
    let mut opts = serde_saphyr::Options::default();
    opts.strict_booleans = true;
    serde_saphyr::from_str_with_options(src, opts)
        .map_err(|e| ValidationError::YamlParse(e.to_string()))
}

pub struct SchemaRegistry {
    bundle: Validator,
    config: Validator,
    evaluation: Validator,
    socket: Validator,
}

impl Default for SchemaRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SchemaRegistry {
    pub fn new() -> Self {
        let compile = |raw: &str, name: &str| {
            let v: Value = serde_json::from_str(raw)
                .unwrap_or_else(|e| panic!("invalid embedded JSON Schema {name}: {e}"));
            jsonschema::draft202012::new(&v)
                .unwrap_or_else(|e| panic!("failed to compile Draft 2020-12 schema {name}: {e}"))
        };
        Self {
            bundle: compile(AGENT_BUNDLE_V1_SCHEMA, "agent-bundle.v1"),
            config: compile(GLOBAL_CONFIG_V1_SCHEMA, "global-config.v1"),
            evaluation: compile(EVALUATION_POLICY_V1_SCHEMA, "evaluation-policy.v1"),
            socket: compile(SOCKET_MESSAGE_V1_SCHEMA, "socket-message.v1"),
        }
    }

    /// Runs Stage 1 (YAML 1.2 + Draft 2020-12 JSON Schema) and Stage 2 (`VAL-02`..`VAL-05`).
    pub fn validate_bundle_yaml(&self, yaml_src: &str) -> Result<Value, ValidationError> {
        let doc = parse_yaml_1_2(yaml_src)?;
        self.validate_bundle_value(&doc)?;
        Ok(doc)
    }

    pub fn validate_bundle_value(&self, doc: &Value) -> Result<(), ValidationError> {
        let mut errors: Vec<String> = self
            .bundle
            .iter_errors(doc)
            .map(|e| format!("VAL-01 schema error at {}: {}", e.instance_path(), e))
            .collect();
        if !errors.is_empty() {
            return Err(ValidationError::Invalid(errors));
        }

        let roles: HashSet<&str> = doc
            .get("roles")
            .and_then(|v| v.as_object())
            .map(|m| m.keys().map(String::as_str).collect())
            .unwrap_or_default();

        // VAL-02b: Validate optional role.delegates references (no unknown targets or self-delegation)
        if let Some(role_map) = doc.get("roles").and_then(|v| v.as_object()) {
            for (rname, rdef) in role_map {
                if let Some(delegates) = rdef.get("delegates").and_then(|v| v.as_object()) {
                    for target_role in delegates.keys() {
                        if target_role == rname {
                            errors.push(format!(
                                "VAL-02: role '{rname}' cannot delegate to itself"
                            ));
                        } else if !roles.contains(target_role.as_str()) {
                            errors.push(format!(
                                "VAL-02: role '{rname}' delegates to unknown role '{target_role}'"
                            ));
                        }
                    }
                }
            }
        }
        let entry = doc["graph"]["entry"].as_str().unwrap_or("");
        let steps = doc["graph"]["steps"]
            .as_object()
            .expect("schema ensures graph.steps is an object");
        let terminals: HashSet<&str> = HashSet::from(["$complete", "$fail", "$escalate"]);

        if !steps.contains_key(entry) {
            errors.push(format!("VAL-02: graph.entry '{entry}' not in graph.steps"));
        }

        let mut adj: HashMap<&str, Vec<(&str, bool, Option<&str>)>> = HashMap::new();
        for (sid, step) in steps {
            match step["kind"].as_str().unwrap_or("") {
                "agent" => {
                    let role = step["role"].as_str().unwrap_or("");
                    if !roles.contains(role) {
                        errors.push(format!("VAL-02: step '{sid}' references unknown role '{role}'"));
                    }
                    if let Some(val) = step.get("validation")
                        && val["kind"].as_str() == Some("reasoning")
                    {
                        let vrole = val["role"].as_str().unwrap_or("");
                        if !roles.contains(vrole) {
                            errors.push(format!(
                                "VAL-02: step '{sid}' reasoning validator references unknown role '{vrole}'"
                            ));
                        }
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
                                        "VAL-02: parallel branch '{sid}.{bid}' references unknown role '{role}'"
                                    ));
                                }
                                let seat = br
                                    .get("seat")
                                    .and_then(|v| v.as_str())
                                    .map(String::from)
                                    .unwrap_or_else(|| format!("{sid}.{bid}"));
                                if !seats.insert(seat.clone()) {
                                    errors.push(format!(
                                        "VAL-05: duplicate parallel seat '{seat}' in step '{sid}'"
                                    ));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }

            let edges = adj.entry(sid.as_str()).or_default();
            if let Some(trans) = step["transitions"].as_object() {
                for (trigger, edge) in trans {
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
                            "VAL-02: transition '{sid}.{trigger}' targets unknown step '{target}'"
                        ));
                    }
                    if let Some(ox) = on_ex
                        && !terminals.contains(ox)
                        && !steps.contains_key(ox)
                    {
                        errors.push(format!(
                            "VAL-02: transition '{sid}.{trigger}.on_exhausted' targets unknown step '{ox}'"
                        ));
                    }
                    edges.push((target, guarded, on_ex));
                }
            }
        }

        // VAL-03: Reachability from entry & static path to $complete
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
                    if let Some(ox) = on_ex
                        && steps.contains_key(ox)
                        && !visited.contains(ox)
                    {
                        stack.push(ox);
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
            errors.push("VAL-03: no path in graph reaches $complete".to_string());
        }

        // VAL-04: Mandatory runtime-enforced cycle guards (ADR-0012)
        fn dfs<'a>(
            u: &'a str,
            steps: &serde_json::Map<String, Value>,
            adj: &HashMap<&'a str, Vec<(&'a str, bool, Option<&'a str>)>>,
            path: &mut Vec<&'a str>,
            guards: &mut Vec<(bool, Option<&'a str>)>,
            errors: &mut Vec<String>,
        ) {
            if let Some(edges) = adj.get(u) {
                for &(tgt, guarded, on_ex) in edges {
                    if !steps.contains_key(tgt) {
                        continue;
                    }
                    if let Some(idx) = path.iter().position(|&n| n == tgt) {
                        let cycle_nodes: HashSet<&str> = path[idx..].iter().copied().collect();
                        let mut valid_guard =
                            guarded && on_ex.map(|ox| !cycle_nodes.contains(ox)).unwrap_or(false);
                        for &(g, ox) in &guards[idx..] {
                            if g && ox.map(|o| !cycle_nodes.contains(o)).unwrap_or(false) {
                                valid_guard = true;
                            }
                        }
                        if !valid_guard {
                            errors.push(format!(
                                "VAL-04: unguarded cycle detected involving step '{tgt}'"
                            ));
                        }
                    } else {
                        path.push(tgt);
                        guards.push((guarded, on_ex));
                        dfs(tgt, steps, adj, path, guards, errors);
                        guards.pop();
                        path.pop();
                    }
                }
            }
        }
        if steps.contains_key(entry) {
            let mut path = vec![entry];
            let mut guards = Vec::new();
            dfs(entry, steps, &adj, &mut path, &mut guards, &mut errors);
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(ValidationError::Invalid(errors))
        }
    }

    pub fn validate_config_yaml(&self, yaml_src: &str) -> Result<Value, ValidationError> {
        let doc = parse_yaml_1_2(yaml_src)?;
        let errs: Vec<String> = self
            .config
            .iter_errors(&doc)
            .map(|e| format!("{}: {}", e.instance_path(), e))
            .collect();
        if errs.is_empty() {
            Ok(doc)
        } else {
            Err(ValidationError::Invalid(errs))
        }
    }

    pub fn validate_evaluation_policy_yaml(&self, yaml_src: &str) -> Result<Value, ValidationError> {
        let doc = parse_yaml_1_2(yaml_src)?;
        let errs: Vec<String> = self
            .evaluation
            .iter_errors(&doc)
            .map(|e| format!("{}: {}", e.instance_path(), e))
            .collect();
        if errs.is_empty() {
            Ok(doc)
        } else {
            Err(ValidationError::Invalid(errs))
        }
    }

    pub fn validate_socket_frame(&self, frame: &Value) -> Result<(), ValidationError> {
        let errs: Vec<String> = self
            .socket
            .iter_errors(frame)
            .map(|e| format!("{}: {}", e.instance_path(), e))
            .collect();
        if errs.is_empty() {
            Ok(())
        } else {
            Err(ValidationError::Invalid(errs))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn yaml_1_2_does_not_coerce_yes_no() {
        let v = parse_yaml_1_2("a: yes\nb: no\nc: true\n").unwrap();
        assert_eq!(v["a"], json!("yes"));
        assert_eq!(v["b"], json!("no"));
        assert_eq!(v["c"], json!(true));
    }

    #[test]
    fn validates_all_checked_in_examples() {
        let reg = SchemaRegistry::new();
        for src in [
            include_str!("../../../documentation/reference/examples/single-agent.bundle.yaml"),
            include_str!("../../../documentation/reference/examples/coding.bundle.yaml"),
            include_str!("../../../documentation/reference/examples/parallel-coding.bundle.yaml"),
        ] {
            reg.validate_bundle_yaml(src).expect("example bundle valid");
        }
        reg.validate_config_yaml(include_str!(
            "../../../documentation/reference/examples/config.v1.yaml"
        ))
        .expect("example config valid");
        reg.validate_evaluation_policy_yaml(include_str!(
            "../../../documentation/reference/examples/evaluation-policy.v1.yaml"
        ))
        .expect("example evaluation policy valid");
    }

    #[test]
    fn rejects_unguarded_cycle_and_escalation_permissions() {
        let reg = SchemaRegistry::new();
        let mut doc = parse_yaml_1_2(include_str!(
            "../../../documentation/reference/examples/coding.bundle.yaml"
        ))
        .unwrap();

        let mut bad_cycle = doc.clone();
        bad_cycle["graph"]["steps"]["review"]["transitions"]["on_reject"] = json!("implement");
        let err = reg.validate_bundle_value(&bad_cycle).unwrap_err();
        assert!(err.to_string().contains("VAL-04"));

        doc["escalation_policy"]["permissions"] = json!({"filesystem": "workspace_write"});
        assert!(reg.validate_bundle_value(&doc).is_err());
    }

    #[test]
    fn validates_role_reasoning_effort_and_delegates() {
        let reg = SchemaRegistry::new();
        let mut doc = parse_yaml_1_2(include_str!(
            "../../../documentation/reference/examples/coding.bundle.yaml"
        ))
        .unwrap();

        doc["roles"]["researcher"] = json!({
            "description": "Fast read-only recon helper",
            "harness": "CPE",
            "model": "gcp.gemini-4-hydrogen",
            "reasoning_effort": "low",
            "instructions": "Recon assigned files.",
            "permissions": { "filesystem": "read_only", "network": "deny" }
        });
        doc["roles"]["planner"]["reasoning_effort"] = json!("high");
        doc["roles"]["planner"]["delegates"] = json!({
            "researcher": { "max_parallel": 4, "purpose": "Parallel recon" }
        });
        reg.validate_bundle_value(&doc)
            .expect("valid reasoning_effort and delegates");

        // Reject unknown delegate target
        let mut bad_target = doc.clone();
        bad_target["roles"]["planner"]["delegates"] = json!({
            "nonexistent": { "max_parallel": 2 }
        });
        assert!(reg.validate_bundle_value(&bad_target).is_err());

        // Reject self-delegation
        let mut self_del = doc.clone();
        self_del["roles"]["planner"]["delegates"] = json!({
            "planner": { "max_parallel": 2 }
        });
        assert!(reg.validate_bundle_value(&self_del).is_err());
    }
}
