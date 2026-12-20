use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::StorageError;

pub const MAX_FILTER_DEPTH: usize = 8;
pub const MAX_FILTER_PREDICATES: usize = 32;
pub const MAX_TRANSFORM_OPS: usize = 64;
pub const MAX_ROUTE_RULES: usize = 32;
pub const MAX_REGEX_PATTERN_BYTES: usize = 1024;
const MAX_FILTER_AST_NODES: usize = 128;
const MAX_DOT_PATH_BYTES: usize = 256;
const MAX_TEMPLATE_VALUE_BYTES: usize = 64 * 1024;
const MAX_TEMPLATE_FIELD_BYTES: usize = 4096;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    Eq,
    Ne,
    Contains,
    NotContains,
    StartsWith,
    EndsWith,
    Gt,
    Gte,
    Lt,
    Lte,
    Exists,
    NotExists,
    Regex,
    In,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterRule {
    #[serde(alias = "field")]
    pub path: String,
    pub op: FilterOp,
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub case_insensitive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FilterExpr {
    Rule(FilterRule),
    All { rules: Vec<FilterExpr> },
    Any { rules: Vec<FilterExpr> },
    Not { rule: Box<FilterExpr> },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TransformSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract_path: Option<String>,
    #[serde(default)]
    pub pick: Vec<String>,
    #[serde(default)]
    pub omit: Vec<String>,
    #[serde(default)]
    pub rename: BTreeMap<String, String>,
    #[serde(default)]
    pub defaults: BTreeMap<String, Value>,
    #[serde(default)]
    pub set: BTreeMap<String, Value>,
    #[serde(default)]
    pub template_fields: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteMatchMode {
    #[default]
    First,
    All,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteRule {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<FilterExpr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<TransformSpec>,
    #[serde(default)]
    pub drop: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_queue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_lane: Option<String>,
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
    pub bundle_id: Option<String>,
    #[serde(default = "default_true")]
    pub stop_on_match: bool,
}

impl Default for RouteRule {
    fn default() -> Self {
        Self {
            name: String::new(),
            when: None,
            transform: None,
            drop: false,
            target_queue: None,
            target_lane: None,
            job_type: None,
            priority: None,
            idempotency_template: None,
            adapter: None,
            agent_target: None,
            bundle_id: None,
            stop_on_match: true,
        }
    }
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn has_strict_template_ctl_chars(s: &str) -> bool {
    s.bytes()
        .any(|b| b == 0 || b == 0x7f || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')))
}

/// Validates a non-empty JSON dot-path (no `..`, no leading/trailing `.`, no control characters).
pub fn validate_dot_path(path: &str) -> Result<(), StorageError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidInput(
            "dot-path cannot be empty".into(),
        ));
    }
    if trimmed.len() > MAX_DOT_PATH_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "dot-path exceeds maximum length of {MAX_DOT_PATH_BYTES} bytes"
        )));
    }
    if has_control_chars(trimmed) {
        return Err(StorageError::InvalidInput(format!(
            "dot-path '{trimmed}' contains invalid control characters"
        )));
    }
    if trimmed.starts_with('.') || trimmed.ends_with('.') || trimmed.contains("..") {
        return Err(StorageError::InvalidInput(format!(
            "invalid dot-path '{trimmed}': cannot start/end with '.' or contain '..'"
        )));
    }
    for seg in trimmed.split('.') {
        if seg.is_empty() {
            return Err(StorageError::InvalidInput(format!(
                "invalid dot-path '{trimmed}': empty segment"
            )));
        }
    }
    Ok(())
}

/// Validates a target queue reference, supporting both local queue names (`tickets`, `agent:x3m:work`)
/// and optional `machine:queue` slug prefixes (`laptop:tickets`, `gpu-01:agent:x3m:work`).
pub fn validate_target_queue_ref(raw: &str) -> Result<(), StorageError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StorageError::InvalidInput(
            "target_queue cannot be empty".into(),
        ));
    }
    if has_control_chars(trimmed) {
        return Err(StorageError::InvalidInput(
            "target_queue contains invalid control characters".into(),
        ));
    }
    if trimmed.starts_with(':')
        || trimmed.ends_with(':')
        || trimmed.contains("::")
        || trimmed.contains("..")
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid target_queue '{raw}': malformed separator"
        )));
    }
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        let p_low = prefix.to_ascii_lowercase();
        let valid_prefix = !p_low.is_empty()
            && p_low.len() <= 64
            && p_low
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if valid_prefix && crate::queue_store::normalize_queue_name(rest).is_ok() {
            return Ok(());
        }
    }
    crate::queue_store::normalize_queue_name(trimmed).map(|_| ())
}

fn validate_filter_node(
    expr: &FilterExpr,
    depth: usize,
    predicates: &mut usize,
    nodes: &mut usize,
) -> Result<(), StorageError> {
    if depth > MAX_FILTER_DEPTH {
        return Err(StorageError::InvalidInput(format!(
            "filter expression exceeds maximum nesting depth of {MAX_FILTER_DEPTH}"
        )));
    }
    *nodes += 1;
    if *nodes > MAX_FILTER_AST_NODES {
        return Err(StorageError::InvalidInput(format!(
            "filter expression exceeds maximum AST node count of {MAX_FILTER_AST_NODES}"
        )));
    }
    match expr {
        FilterExpr::Rule(rule) => {
            *predicates += 1;
            if *predicates > MAX_FILTER_PREDICATES {
                return Err(StorageError::InvalidInput(format!(
                    "filter expression exceeds maximum predicate count of {MAX_FILTER_PREDICATES}"
                )));
            }
            validate_dot_path(&rule.path)?;
            match rule.op {
                FilterOp::Regex => {
                    let Some(pat) = rule.value.as_str() else {
                        return Err(StorageError::InvalidInput(
                            "regex filter rule requires a string pattern in 'value'".into(),
                        ));
                    };
                    if pat.is_empty() {
                        return Err(StorageError::InvalidInput(
                            "regex filter pattern cannot be empty".into(),
                        ));
                    }
                    if pat.len() > MAX_REGEX_PATTERN_BYTES {
                        return Err(StorageError::InvalidInput(format!(
                            "regex filter pattern exceeds maximum length of {MAX_REGEX_PATTERN_BYTES} bytes"
                        )));
                    }
                    if pat.bytes().any(|b| b == 0) {
                        return Err(StorageError::InvalidInput(
                            "regex filter pattern cannot contain NUL bytes".into(),
                        ));
                    }
                }
                FilterOp::In => {
                    let Some(arr) = rule.value.as_array() else {
                        return Err(StorageError::InvalidInput(
                            "'in' filter rule requires an array in 'value'".into(),
                        ));
                    };
                    if arr.len() > 256 {
                        return Err(StorageError::InvalidInput(
                            "'in' filter rule array cannot exceed 256 elements".into(),
                        ));
                    }
                }
                FilterOp::Gt | FilterOp::Gte | FilterOp::Lt | FilterOp::Lte => {
                    if !rule.value.is_number() && !rule.value.is_string() {
                        return Err(StorageError::InvalidInput(
                            "ordering filter rule (gt/gte/lt/lte) requires a number or string value"
                                .into(),
                        ));
                    }
                }
                FilterOp::StartsWith | FilterOp::EndsWith => {
                    if !rule.value.is_string() {
                        return Err(StorageError::InvalidInput(
                            "starts_with/ends_with filter rule requires a string value".into(),
                        ));
                    }
                }
                FilterOp::Eq
                | FilterOp::Ne
                | FilterOp::Contains
                | FilterOp::NotContains
                | FilterOp::Exists
                | FilterOp::NotExists => {}
            }
            Ok(())
        }
        FilterExpr::All { rules } | FilterExpr::Any { rules } => {
            if rules.is_empty() {
                return Err(StorageError::InvalidInput(
                    "logical filter group (all/any) must contain at least one rule".into(),
                ));
            }
            for child in rules {
                validate_filter_node(child, depth + 1, predicates, nodes)?;
            }
            Ok(())
        }
        FilterExpr::Not { rule } => validate_filter_node(rule, depth + 1, predicates, nodes),
    }
}

pub fn validate_filter_expr(expr: &FilterExpr) -> Result<(), StorageError> {
    let mut predicates = 0usize;
    let mut nodes = 0usize;
    validate_filter_node(expr, 1, &mut predicates, &mut nodes)
}

pub fn validate_transform_spec(spec: &TransformSpec) -> Result<(), StorageError> {
    let total_ops = usize::from(spec.template.is_some())
        + usize::from(spec.extract_path.is_some())
        + spec.pick.len()
        + spec.omit.len()
        + spec.rename.len()
        + spec.defaults.len()
        + spec.set.len()
        + spec.template_fields.len();
    if total_ops > MAX_TRANSFORM_OPS {
        return Err(StorageError::InvalidInput(format!(
            "transform spec has {total_ops} operations, exceeding maximum of {MAX_TRANSFORM_OPS}"
        )));
    }
    if let Some(ref tpl) = spec.template
        && serde_json::to_vec(tpl)?.len() > MAX_TEMPLATE_VALUE_BYTES
    {
        return Err(StorageError::InvalidInput(format!(
            "transform template exceeds maximum size of {MAX_TEMPLATE_VALUE_BYTES} bytes"
        )));
    }
    if let Some(ref ep) = spec.extract_path {
        validate_dot_path(ep)?;
    }
    for p in &spec.pick {
        validate_dot_path(p)?;
    }
    for p in &spec.omit {
        validate_dot_path(p)?;
    }
    for (from, to) in &spec.rename {
        validate_dot_path(from)?;
        validate_dot_path(to)?;
    }
    for k in spec.defaults.keys() {
        validate_dot_path(k)?;
    }
    for k in spec.set.keys() {
        validate_dot_path(k)?;
    }
    for (k, tpl) in &spec.template_fields {
        validate_dot_path(k)?;
        if tpl.len() > MAX_TEMPLATE_FIELD_BYTES {
            return Err(StorageError::InvalidInput(format!(
                "transform template_fields['{k}'] exceeds maximum length of {MAX_TEMPLATE_FIELD_BYTES} bytes"
            )));
        }
        if has_strict_template_ctl_chars(tpl) {
            return Err(StorageError::InvalidInput(format!(
                "transform template_fields['{k}'] contains invalid control characters"
            )));
        }
    }
    Ok(())
}

pub fn validate_route_rules(rules: &[RouteRule]) -> Result<(), StorageError> {
    if rules.len() > MAX_ROUTE_RULES {
        return Err(StorageError::InvalidInput(format!(
            "route rules count {} exceeds maximum of {MAX_ROUTE_RULES}",
            rules.len()
        )));
    }
    for (idx, rule) in rules.iter().enumerate() {
        let name = rule.name.trim();
        if name.is_empty() {
            return Err(StorageError::InvalidInput(format!(
                "route rule #{idx} name cannot be empty"
            )));
        }
        if name.len() > 96 || has_control_chars(name) {
            return Err(StorageError::InvalidInput(format!(
                "route rule '{name}' has invalid name (max 96 chars, no control characters)"
            )));
        }
        if let Some(ref when) = rule.when {
            validate_filter_expr(when)?;
        }
        if let Some(ref transform) = rule.transform {
            validate_transform_spec(transform)?;
        }
        if let Some(ref tq) = rule.target_queue {
            validate_target_queue_ref(tq)?;
        }
        if let Some(ref tl) = rule.target_lane {
            let _ = crate::queue_store::normalize_lane_name(tl)?;
        }
        if let Some(ref jt) = rule.job_type {
            let t = jt.trim();
            if t.is_empty() || t.len() > 96 || has_control_chars(t) {
                return Err(StorageError::InvalidInput(format!(
                    "route rule '{name}' has invalid job_type"
                )));
            }
        }
        if let Some(prio) = rule.priority
            && !(-100..=100).contains(&prio)
        {
            return Err(StorageError::InvalidInput(format!(
                "route rule '{name}' priority {prio} out of bounds (-100..=100)"
            )));
        }
        if let Some(ref itpl) = rule.idempotency_template
            && (itpl.len() > 512 || has_control_chars(itpl))
        {
            return Err(StorageError::InvalidInput(format!(
                "route rule '{name}' has invalid idempotency_template"
            )));
        }
        if let Some(ref adapter) = rule.adapter {
            let _ = crate::adapter_store::normalize_adapter_name(adapter)?;
        }
        if let Some(ref target) = rule.agent_target {
            let t = target.trim();
            if t.is_empty() || t.len() > 128 || has_control_chars(t) {
                return Err(StorageError::InvalidInput(format!(
                    "route rule '{name}' has invalid agent_target"
                )));
            }
        }
        if let Some(ref bid) = rule.bundle_id {
            let t = bid.trim();
            if t.is_empty() || t.len() > 128 || has_control_chars(t) {
                return Err(StorageError::InvalidInput(format!(
                    "route rule '{name}' has invalid bundle_id"
                )));
            }
        }
    }
    Ok(())
}
