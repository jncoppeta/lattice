//! Deterministic, linear-time (ReDoS-safe) filter, template, transform, and routing
//! engine for Lattice's Zero-Script Automation Runtime.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use lattice_storage::queue_store::{normalize_lane_name, normalize_queue_name};
use lattice_storage::transform::{
    FilterExpr, FilterOp, FilterRule, MAX_FILTER_DEPTH, MAX_REGEX_PATTERN_BYTES, RouteMatchMode,
    RouteRule, TransformSpec,
};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const MAX_REGEX_INPUT_BYTES: usize = 64 * 1024;
pub const MAX_TEMPLATE_EXPANSIONS: usize = 256;
pub const MAX_TRANSFORM_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

const MAX_REGEX_CACHE_ENTRIES: usize = 256;
const MAX_ROUTE_FANOUT: usize = 32;
const MAX_TEMPLATE_DEPTH: usize = 32;

static REGEX_CACHE: OnceLock<Mutex<HashMap<(String, bool), Regex>>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineQueueRef {
    pub machine: Option<String>,
    pub queue: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteMatch {
    pub rule_name: String,
    pub payload: Value,
    pub drop: bool,
    pub target_queue: Option<MachineQueueRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_lane: Option<String>,
    pub job_type: Option<String>,
    pub priority: Option<i32>,
    pub idempotency_key: Option<String>,
    pub adapter: Option<String>,
    pub agent_target: Option<String>,
    pub bundle_id: Option<String>,
}

fn get_or_compile_regex(pattern: &str, case_insensitive: bool) -> Result<Regex, String> {
    if pattern.is_empty() {
        return Err("regex filter pattern cannot be empty".into());
    }
    if pattern.len() > MAX_REGEX_PATTERN_BYTES {
        return Err(format!(
            "regex filter pattern exceeds maximum length of {MAX_REGEX_PATTERN_BYTES} bytes"
        ));
    }
    if pattern.bytes().any(|b| b == 0) {
        return Err("regex filter pattern cannot contain NUL bytes".into());
    }

    let cache = REGEX_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (pattern.to_string(), case_insensitive);
    {
        let guard = cache.lock().unwrap();
        if let Some(re) = guard.get(&key) {
            return Ok(re.clone());
        }
    }

    let compiled = RegexBuilder::new(pattern)
        .size_limit(512 * 1024)
        .dfa_size_limit(512 * 1024)
        .nest_limit(64)
        .case_insensitive(case_insensitive)
        .build()
        .map_err(|e| format!("invalid regex pattern '{pattern}': {e}"))?;

    let mut guard = cache.lock().unwrap();
    if guard.len() >= MAX_REGEX_CACHE_ENTRIES {
        guard.clear();
    }
    guard.insert(key, compiled.clone());
    Ok(compiled)
}

/// Extracts a nested JSON value by dot-separated path, supporting both object keys
/// and numeric array index segments (e.g. `items.0.id`).
pub fn extract_dot_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut cur = root;
    for seg in trimmed.split('.') {
        if seg.is_empty() {
            return None;
        }
        match cur {
            Value::Object(map) => {
                cur = map.get(seg)?;
            }
            Value::Array(arr) => {
                let idx = seg.parse::<usize>().ok()?;
                cur = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn as_exact_int(n: &serde_json::Number) -> Option<i128> {
    if let Some(i) = n.as_i64() {
        Some(i128::from(i))
    } else {
        n.as_u64().map(i128::from)
    }
}

fn values_equal(a: &Value, b: &Value, case_insensitive: bool) -> bool {
    match (a, b) {
        (Value::String(sa), Value::String(sb)) => {
            if case_insensitive {
                sa.to_lowercase() == sb.to_lowercase()
            } else {
                sa == sb
            }
        }
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(ia), Some(ib)) = (as_exact_int(na), as_exact_int(nb)) {
                return ia == ib;
            }
            match (na.as_f64(), nb.as_f64()) {
                (Some(fa), Some(fb)) if fa.is_finite() && fb.is_finite() => fa == fb,
                _ => false,
            }
        }
        _ => a == b,
    }
}

fn compare_values(a: &Value, b: &Value, case_insensitive: bool) -> Option<Ordering> {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => {
            if let (Some(ia), Some(ib)) = (as_exact_int(na), as_exact_int(nb)) {
                return Some(ia.cmp(&ib));
            }
            let (Some(fa), Some(fb)) = (na.as_f64(), nb.as_f64()) else {
                return None;
            };
            if !fa.is_finite() || !fb.is_finite() {
                return None;
            }
            fa.partial_cmp(&fb)
        }
        (Value::String(sa), Value::String(sb)) => {
            if case_insensitive {
                Some(sa.to_lowercase().cmp(&sb.to_lowercase()))
            } else {
                Some(sa.cmp(sb))
            }
        }
        _ => None,
    }
}

fn eval_filter_rule(rule: &FilterRule, root: &Value) -> Result<bool, String> {
    let actual = extract_dot_path(root, &rule.path);
    match rule.op {
        FilterOp::Exists => Ok(matches!(actual, Some(v) if !v.is_null())),
        FilterOp::NotExists => Ok(!matches!(actual, Some(v) if !v.is_null())),
        FilterOp::Eq => Ok(actual.is_some_and(|a| values_equal(a, &rule.value, rule.case_insensitive))),
        FilterOp::Ne => Ok(!actual.is_some_and(|a| values_equal(a, &rule.value, rule.case_insensitive))),
        FilterOp::Contains => {
            let matched = match actual {
                Some(Value::String(hay)) => match &rule.value {
                    Value::String(needle) => {
                        if rule.case_insensitive {
                            hay.to_lowercase().contains(&needle.to_lowercase())
                        } else {
                            hay.contains(needle.as_str())
                        }
                    }
                    _ => false,
                },
                Some(Value::Array(arr)) => arr
                    .iter()
                    .any(|el| values_equal(el, &rule.value, rule.case_insensitive)),
                _ => false,
            };
            Ok(matched)
        }
        FilterOp::NotContains => {
            let contains = match actual {
                Some(Value::String(hay)) => match &rule.value {
                    Value::String(needle) => {
                        if rule.case_insensitive {
                            hay.to_lowercase().contains(&needle.to_lowercase())
                        } else {
                            hay.contains(needle.as_str())
                        }
                    }
                    _ => false,
                },
                Some(Value::Array(arr)) => arr
                    .iter()
                    .any(|el| values_equal(el, &rule.value, rule.case_insensitive)),
                _ => false,
            };
            Ok(!contains)
        }
        FilterOp::StartsWith => {
            let matched = match (actual, &rule.value) {
                (Some(Value::String(s)), Value::String(pfx)) => {
                    if rule.case_insensitive {
                        s.to_lowercase().starts_with(&pfx.to_lowercase())
                    } else {
                        s.starts_with(pfx.as_str())
                    }
                }
                _ => false,
            };
            Ok(matched)
        }
        FilterOp::EndsWith => {
            let matched = match (actual, &rule.value) {
                (Some(Value::String(s)), Value::String(sfx)) => {
                    if rule.case_insensitive {
                        s.to_lowercase().ends_with(&sfx.to_lowercase())
                    } else {
                        s.ends_with(sfx.as_str())
                    }
                }
                _ => false,
            };
            Ok(matched)
        }
        FilterOp::Gt => Ok(actual
            .and_then(|a| compare_values(a, &rule.value, rule.case_insensitive))
            .is_some_and(|ord| ord == Ordering::Greater)),
        FilterOp::Gte => Ok(actual
            .and_then(|a| compare_values(a, &rule.value, rule.case_insensitive))
            .is_some_and(|ord| matches!(ord, Ordering::Greater | Ordering::Equal))),
        FilterOp::Lt => Ok(actual
            .and_then(|a| compare_values(a, &rule.value, rule.case_insensitive))
            .is_some_and(|ord| ord == Ordering::Less)),
        FilterOp::Lte => Ok(actual
            .and_then(|a| compare_values(a, &rule.value, rule.case_insensitive))
            .is_some_and(|ord| matches!(ord, Ordering::Less | Ordering::Equal))),
        FilterOp::In => {
            let Some(arr) = rule.value.as_array() else {
                return Err("'in' filter rule requires an array in 'value'".into());
            };
            Ok(actual.is_some_and(|a| {
                arr.iter()
                    .any(|item| values_equal(a, item, rule.case_insensitive))
            }))
        }
        FilterOp::Regex => {
            let Some(pat) = rule.value.as_str() else {
                return Err("regex filter rule requires a string pattern in 'value'".into());
            };
            let re = get_or_compile_regex(pat, rule.case_insensitive)?;
            let Some(Value::String(hay)) = actual else {
                return Ok(false);
            };
            if hay.len() > MAX_REGEX_INPUT_BYTES {
                return Err(format!(
                    "regex input at path '{}' exceeds maximum length of {MAX_REGEX_INPUT_BYTES} bytes",
                    rule.path
                ));
            }
            Ok(re.is_match(hay))
        }
    }
}

fn eval_filter_depth(expr: &FilterExpr, root: &Value, depth: usize) -> Result<bool, String> {
    if depth > MAX_FILTER_DEPTH {
        return Err(format!(
            "filter expression exceeds maximum nesting depth of {MAX_FILTER_DEPTH}"
        ));
    }
    match expr {
        FilterExpr::Rule(rule) => eval_filter_rule(rule, root),
        FilterExpr::All { rules } => {
            for r in rules {
                if !eval_filter_depth(r, root, depth + 1)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        FilterExpr::Any { rules } => {
            for r in rules {
                if eval_filter_depth(r, root, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        FilterExpr::Not { rule } => Ok(!eval_filter_depth(rule, root, depth + 1)?),
    }
}

/// Evaluates a declarative `FilterExpr` AST against a JSON value with nesting depth guard (`<= 8`).
pub fn eval_filter(expr: &FilterExpr, root: &Value) -> Result<bool, String> {
    eval_filter_depth(expr, root, 1)
}

enum PipeVal<'a> {
    Raw(Option<&'a Value>),
    Str(String),
}

impl<'a> PipeVal<'a> {
    fn is_missing_or_empty(&self) -> bool {
        match self {
            PipeVal::Raw(None) | PipeVal::Raw(Some(Value::Null)) => true,
            PipeVal::Raw(Some(Value::String(s))) => s.is_empty(),
            PipeVal::Str(s) => s.is_empty(),
            _ => false,
        }
    }

    fn into_string(self) -> String {
        match self {
            PipeVal::Raw(None) | PipeVal::Raw(Some(Value::Null)) => String::new(),
            PipeVal::Raw(Some(Value::String(s))) => s.clone(),
            PipeVal::Raw(Some(Value::Number(n))) => n.to_string(),
            PipeVal::Raw(Some(Value::Bool(b))) => b.to_string(),
            PipeVal::Raw(Some(other)) => serde_json::to_string(other).unwrap_or_default(),
            PipeVal::Str(s) => s,
        }
    }

    fn into_json_string(self) -> String {
        match self {
            PipeVal::Raw(None) => "null".to_string(),
            PipeVal::Raw(Some(v)) => serde_json::to_string(v).unwrap_or_else(|_| "null".into()),
            PipeVal::Str(s) => serde_json::to_string(&s).unwrap_or_else(|_| "\"\"".into()),
        }
    }
}

/// Splits a template expression on `|` while ignoring `|` inside single/double quotes.
fn split_pipes(expr: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = expr.as_bytes();
    let mut start = 0usize;
    let mut in_quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match in_quote {
            Some(q) => {
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    in_quote = None;
                }
            }
            None => {
                if b == b'\'' || b == b'"' {
                    in_quote = Some(b);
                } else if b == b'|' {
                    parts.push(&expr[start..i]);
                    start = i + 1;
                }
            }
        }
        i += 1;
    }
    parts.push(&expr[start..]);
    parts
}

fn unquote_arg(raw: &str) -> String {
    let t = raw.trim();
    if t.len() >= 2
        && ((t.starts_with('\'') && t.ends_with('\''))
            || (t.starts_with('"') && t.ends_with('"')))
    {
        let inner = &t[1..t.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\'
                && let Some(next) = chars.next()
            {
                match next {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    other => out.push(other),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        t.to_string()
    }
}

fn eval_template_expression(expr: &str, root: &Value) -> Result<String, String> {
    let segments = split_pipes(expr);
    let path = segments.first().map(|s| s.trim()).unwrap_or("");
    let mut val = if path.is_empty() {
        PipeVal::Raw(None)
    } else {
        PipeVal::Raw(extract_dot_path(root, path))
    };

    for raw_pipe in segments.iter().skip(1) {
        let pipe = raw_pipe.trim();
        if pipe.is_empty() {
            continue;
        }
        if pipe == "trim" {
            val = PipeVal::Str(val.into_string().trim().to_string());
        } else if pipe == "lower" {
            val = PipeVal::Str(val.into_string().to_lowercase());
        } else if pipe == "upper" {
            val = PipeVal::Str(val.into_string().to_uppercase());
        } else if pipe == "json" {
            val = PipeVal::Str(val.into_json_string());
        } else if let Some(rest) = pipe.strip_prefix("default(")
            && let Some(arg) = rest.strip_suffix(')')
        {
            if val.is_missing_or_empty() {
                val = PipeVal::Str(unquote_arg(arg));
            }
        } else if let Some(rest) = pipe.strip_prefix("truncate(")
            && let Some(arg) = rest.strip_suffix(')')
        {
            let max_chars: usize = arg
                .trim()
                .parse()
                .map_err(|_| format!("invalid truncate(N) length '{arg}'"))?;
            let truncated: String = val.into_string().chars().take(max_chars).collect();
            val = PipeVal::Str(truncated);
        } else {
            return Err(format!("unsupported template pipe '{pipe}'"));
        }
    }

    Ok(val.into_string())
}

fn charge_bytes(remaining_bytes: &mut usize, n: usize) -> Result<(), String> {
    if n > *remaining_bytes {
        return Err(format!(
            "rendered template exceeded maximum output size of {MAX_TRANSFORM_OUTPUT_BYTES} bytes"
        ));
    }
    *remaining_bytes -= n;
    Ok(())
}

/// Computes a bounded lower-bound serialized JSON byte size for `val`, bailing immediately
/// as soon as the running total exceeds `max_bytes` so repeated cloning cannot OOM.
fn json_byte_size_capped(val: &Value, max_bytes: usize) -> Result<usize, String> {
    let mut total = 0usize;
    let mut stack = vec![val];
    while let Some(cur) = stack.pop() {
        let add = match cur {
            Value::Null => 4,
            Value::Bool(true) => 4,
            Value::Bool(false) => 5,
            Value::Number(n) => n.to_string().len(),
            Value::String(s) => s.len().saturating_add(2),
            Value::Array(arr) => {
                for item in arr {
                    stack.push(item);
                }
                arr.len().saturating_sub(1).saturating_add(2)
            }
            Value::Object(map) => {
                let mut overhead = map.len().saturating_sub(1).saturating_add(2);
                for (k, v) in map {
                    overhead = overhead.saturating_add(k.len().saturating_add(3));
                    if total.saturating_add(overhead) > max_bytes {
                        return Err(format!(
                            "rendered template exceeded maximum output size of {MAX_TRANSFORM_OUTPUT_BYTES} bytes"
                        ));
                    }
                    stack.push(v);
                }
                overhead
            }
        };
        total = total.saturating_add(add);
        if total > max_bytes {
            return Err(format!(
                "rendered template exceeded maximum output size of {MAX_TRANSFORM_OUTPUT_BYTES} bytes"
            ));
        }
    }
    Ok(total)
}

fn render_string_template_counted(
    tpl: &str,
    root: &Value,
    expansions: &mut usize,
    remaining_bytes: &mut usize,
) -> Result<String, String> {
    let mut out = String::with_capacity(tpl.len().min(*remaining_bytes));
    let mut rest = tpl;
    while let Some(open) = rest.find("{{") {
        charge_bytes(remaining_bytes, open)?;
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            charge_bytes(remaining_bytes, 2)?;
            out.push_str("{{");
            rest = after_open;
            continue;
        };
        *expansions += 1;
        if *expansions > MAX_TEMPLATE_EXPANSIONS {
            return Err(format!(
                "template expansion count exceeded maximum of {MAX_TEMPLATE_EXPANSIONS}"
            ));
        }
        let expr = &after_open[..close];
        let rendered = eval_template_expression(expr, root)?;
        charge_bytes(remaining_bytes, rendered.len())?;
        out.push_str(&rendered);
        rest = &after_open[close + 2..];
    }
    charge_bytes(remaining_bytes, rest.len())?;
    out.push_str(rest);
    Ok(out)
}

/// Renders a string template containing `{{path}}` placeholders and optional pipes
/// (`| trim`, `| lower`, `| upper`, `| default('fallback')`, `| truncate(N)`, `| json`),
/// enforcing `MAX_TEMPLATE_EXPANSIONS` (256) and `MAX_TRANSFORM_OUTPUT_BYTES` (2 MiB).
pub fn render_string_template(tpl: &str, root: &Value) -> Result<String, String> {
    let mut expansions = 0usize;
    let mut remaining_bytes = MAX_TRANSFORM_OUTPUT_BYTES;
    render_string_template_counted(tpl, root, &mut expansions, &mut remaining_bytes)
}

fn render_value_template(
    tpl: &Value,
    root: &Value,
    expansions: &mut usize,
    remaining_bytes: &mut usize,
    depth: usize,
) -> Result<Value, String> {
    if depth > MAX_TEMPLATE_DEPTH {
        return Err(format!(
            "transform template exceeds maximum nesting depth of {MAX_TEMPLATE_DEPTH}"
        ));
    }
    match tpl {
        Value::String(s) => {
            // Preserve native JSON type when a string is an exact single "{{path}}" placeholder (no pipes).
            if let Some(inner) = s.strip_prefix("{{").and_then(|r| r.strip_suffix("}}"))
                && !inner.contains("{{")
                && !inner.contains("}}")
                && !inner.contains('|')
            {
                *expansions += 1;
                if *expansions > MAX_TEMPLATE_EXPANSIONS {
                    return Err(format!(
                        "template expansion count exceeded maximum of {MAX_TEMPLATE_EXPANSIONS}"
                    ));
                }
                let path = inner.trim();
                return match extract_dot_path(root, path) {
                    Some(val) => {
                        let sz = json_byte_size_capped(val, *remaining_bytes)?;
                        *remaining_bytes -= sz;
                        Ok(val.clone())
                    }
                    None => {
                        charge_bytes(remaining_bytes, 4)?;
                        Ok(Value::Null)
                    }
                };
            }
            charge_bytes(remaining_bytes, 2)?;
            let rendered =
                render_string_template_counted(s, root, expansions, remaining_bytes)?;
            Ok(Value::String(rendered))
        }
        Value::Array(arr) => {
            charge_bytes(remaining_bytes, arr.len().saturating_sub(1).saturating_add(2))?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(render_value_template(
                    item,
                    root,
                    expansions,
                    remaining_bytes,
                    depth + 1,
                )?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            charge_bytes(remaining_bytes, map.len().saturating_sub(1).saturating_add(2))?;
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                charge_bytes(remaining_bytes, k.len().saturating_add(3))?;
                out.insert(
                    k.clone(),
                    render_value_template(v, root, expansions, remaining_bytes, depth + 1)?,
                );
            }
            Ok(Value::Object(out))
        }
        primitive => {
            let sz = json_byte_size_capped(primitive, *remaining_bytes)?;
            *remaining_bytes -= sz;
            Ok(primitive.clone())
        }
    }
}

fn set_dot_path(target: &mut Value, path: &str, value: Value) {
    let segs: Vec<&str> = path
        .trim()
        .split('.')
        .filter(|s| !s.is_empty())
        .collect();
    if segs.is_empty() {
        return;
    }
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let mut cur = target;
    for seg in &segs[..segs.len() - 1] {
        let map = cur.as_object_mut().expect("ensured object");
        let entry = map
            .entry((*seg).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        cur = entry;
    }
    if let Some(map) = cur.as_object_mut() {
        map.insert(segs[segs.len() - 1].to_string(), value);
    }
}

fn remove_dot_path(target: &mut Value, path: &str) -> Option<Value> {
    let segs: Vec<&str> = path
        .trim()
        .split('.')
        .filter(|s| !s.is_empty())
        .collect();
    if segs.is_empty() {
        return None;
    }
    let mut cur = target;
    for seg in &segs[..segs.len() - 1] {
        cur = cur.as_object_mut()?.get_mut(*seg)?;
    }
    cur.as_object_mut()?.remove(segs[segs.len() - 1])
}

/// Applies a declarative `TransformSpec` (`extract_path`, `template`, `pick`, `omit`,
/// `rename`, `defaults`, `set`, `template_fields`) to a JSON value, enforcing
/// `MAX_TRANSFORM_OUTPUT_BYTES` (2 MiB).
pub fn apply_transform(spec: &TransformSpec, root: &Value) -> Result<Value, String> {
    let mut cur = if let Some(ref ep) = spec.extract_path {
        extract_dot_path(root, ep).cloned().unwrap_or(Value::Null)
    } else {
        root.clone()
    };

    let mut expansions = 0usize;
    let mut remaining_bytes = MAX_TRANSFORM_OUTPUT_BYTES;
    if let Some(ref tpl) = spec.template {
        cur = render_value_template(tpl, &cur, &mut expansions, &mut remaining_bytes, 1)?;
    }

    if !spec.pick.is_empty() {
        let mut picked = Value::Object(Map::new());
        for p in &spec.pick {
            if let Some(v) = extract_dot_path(&cur, p) {
                set_dot_path(&mut picked, p, v.clone());
            }
        }
        cur = picked;
    }

    for p in &spec.omit {
        let _ = remove_dot_path(&mut cur, p);
    }

    for (from, to) in &spec.rename {
        if let Some(v) = remove_dot_path(&mut cur, from) {
            set_dot_path(&mut cur, to, v);
        }
    }

    for (k, default_val) in &spec.defaults {
        let missing_or_null = match extract_dot_path(&cur, k) {
            None | Some(Value::Null) => true,
            Some(_) => false,
        };
        if missing_or_null {
            set_dot_path(&mut cur, k, default_val.clone());
        }
    }

    for (k, val) in &spec.set {
        set_dot_path(&mut cur, k, val.clone());
    }

    if !spec.template_fields.is_empty() {
        let snapshot = cur.clone();
        for (k, tpl) in &spec.template_fields {
            let rendered =
                render_string_template_counted(tpl, &snapshot, &mut expansions, &mut remaining_bytes)?;
            set_dot_path(&mut cur, k, Value::String(rendered));
        }
    }

    let serialized_len = serde_json::to_vec(&cur)
        .map_err(|e| format!("failed to serialize transformed payload: {e}"))?
        .len();
    if serialized_len > MAX_TRANSFORM_OUTPUT_BYTES {
        return Err(format!(
            "transformed payload ({serialized_len} bytes) exceeds maximum allowed size ({MAX_TRANSFORM_OUTPUT_BYTES} bytes)"
        ));
    }

    Ok(cur)
}

fn validate_machine_slug(raw: &str) -> Result<String, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty()
        || s.len() > 64
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(format!("invalid target machine slug '{raw}'"));
    }
    Ok(s)
}

/// Parses a queue target reference into an optional remote machine slug and normalized
/// queue name.
///
/// Supports:
/// - Local queues: `"tickets"`, `"local:tickets"`, `"@local/tickets"`
/// - Scoped local agent/run/seat namespaces (NEVER misparsed as remote machines!):
///   `"agent:<slug>:<name>"`, `"run:<id>:<name>"`, `"seat.<slug>.*"`, `"seat:<slug>:<name>"`
/// - Remote queues: `"laptop:tickets"`, `"@laptop/tickets"`, `"gpu-01:agent:x3m:work"`
pub fn parse_machine_queue_ref(raw: &str) -> Result<MachineQueueRef, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("target queue reference cannot be empty".into());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("target queue reference contains invalid control characters".into());
    }
    if trimmed.starts_with(':')
        || trimmed.ends_with(':')
        || trimmed.contains("::")
        || trimmed.contains("..")
    {
        return Err(format!("invalid target queue reference '{raw}'"));
    }

    // Syntax 1: "@peer/queue" or "@local/queue"
    if let Some(after_at) = trimmed.strip_prefix('@') {
        let Some((peer_raw, queue_raw)) = after_at.split_once('/') else {
            return Err(format!(
                "invalid @machine/queue reference '{raw}': missing '/'"
            ));
        };
        let peer = validate_machine_slug(peer_raw)?;
        let queue = normalize_queue_name(queue_raw).map_err(|e| e.to_string())?;
        if peer == "local" {
            return Ok(MachineQueueRef {
                machine: None,
                queue,
            });
        }
        return Ok(MachineQueueRef {
            machine: Some(peer),
            queue,
        });
    }

    // Syntax 2: "prefix:rest" — distinguish local reserved namespaces from remote machine slugs
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        let p_low = prefix.to_ascii_lowercase();
        if p_low == "local" {
            let queue = normalize_queue_name(rest).map_err(|e| e.to_string())?;
            return Ok(MachineQueueRef {
                machine: None,
                queue,
            });
        }
        if p_low == "agent"
            || p_low == "run"
            || p_low == "seat"
            || p_low.starts_with("seat.")
        {
            let queue = normalize_queue_name(trimmed).map_err(|e| e.to_string())?;
            return Ok(MachineQueueRef {
                machine: None,
                queue,
            });
        }
        let machine = validate_machine_slug(prefix)?;
        let queue = normalize_queue_name(rest).map_err(|e| e.to_string())?;
        return Ok(MachineQueueRef {
            machine: Some(machine),
            queue,
        });
    }

    // Syntax 3: plain local queue name (including "seat.<slug>.*")
    let queue = normalize_queue_name(trimmed).map_err(|e| e.to_string())?;
    Ok(MachineQueueRef {
        machine: None,
        queue,
    })
}

/// Evaluates declarative `RouteRule` entries against `root`, capping fan-out at 32 matches,
/// respecting `RouteMatchMode::First`/`All` and `stop_on_match`, applying per-rule transforms,
/// and rendering `idempotency_template`.
pub fn evaluate_routes(
    rules: &[RouteRule],
    mode: RouteMatchMode,
    root: &Value,
) -> Result<Vec<RouteMatch>, String> {
    let mut matches = Vec::new();
    for rule in rules {
        if matches.len() >= MAX_ROUTE_FANOUT {
            break;
        }
        let matched = match rule.when {
            Some(ref expr) => eval_filter(expr, root)?,
            None => true,
        };
        if !matched {
            continue;
        }

        let payload = match rule.transform {
            Some(ref ts) => apply_transform(ts, root)?,
            None => root.clone(),
        };
        let target_queue = match rule.target_queue {
            Some(ref tq) => Some(parse_machine_queue_ref(tq)?),
            None => None,
        };
        let target_lane = match rule.target_lane {
            Some(ref tl) => Some(normalize_lane_name(tl).map_err(|e| e.to_string())?),
            None => None,
        };
        let idempotency_key = match rule.idempotency_template {
            Some(ref tpl) => {
                let rendered = render_string_template(tpl, &payload)?;
                let trimmed = rendered.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            None => None,
        };

        matches.push(RouteMatch {
            rule_name: rule.name.clone(),
            payload,
            drop: rule.drop,
            target_queue,
            target_lane,
            job_type: rule.job_type.clone(),
            priority: rule.priority,
            idempotency_key,
            adapter: rule.adapter.clone(),
            agent_target: rule.agent_target.clone(),
            bundle_id: rule.bundle_id.clone(),
        });

        match mode {
            RouteMatchMode::First => {
                if rule.stop_on_match {
                    break;
                }
            }
            RouteMatchMode::All => {
                if rule.drop && rule.stop_on_match {
                    break;
                }
            }
        }
    }
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;

    fn rule(path: &str, op: FilterOp, value: Value, case_insensitive: bool) -> FilterExpr {
        FilterExpr::Rule(FilterRule {
            path: path.into(),
            op,
            value,
            case_insensitive,
        })
    }

    #[test]
    fn dot_path_and_all_filter_ops_including_exact_int_and_depth_guard() {
        let doc = json!({
            "id": 9007199254740993i64,
            "status": "Open",
            "title": "Urgent: Billing Failure",
            "tags": ["billing", "P1"],
            "score": 9.5,
            "items": [{ "code": "ABC-123" }],
            "empty": null
        });

        assert_eq!(extract_dot_path(&doc, "items.0.code"), Some(&json!("ABC-123")));
        assert_eq!(extract_dot_path(&doc, "items.5.code"), None);

        // Exact integer comparison (beyond 2^53 where f64 loses precision!)
        assert!(eval_filter(&rule("id", FilterOp::Eq, json!(9007199254740993i64), false), &doc).unwrap());
        assert!(!eval_filter(&rule("id", FilterOp::Eq, json!(9007199254740992i64), false), &doc).unwrap());
        assert!(eval_filter(&rule("id", FilterOp::Gt, json!(9007199254740992i64), false), &doc).unwrap());

        // Eq / Ne / case-insensitive
        assert!(eval_filter(&rule("status", FilterOp::Eq, json!("open"), true), &doc).unwrap());
        assert!(!eval_filter(&rule("status", FilterOp::Eq, json!("open"), false), &doc).unwrap());
        assert!(eval_filter(&rule("status", FilterOp::Ne, json!("closed"), false), &doc).unwrap());

        // Contains / NotContains (string & array)
        assert!(eval_filter(&rule("title", FilterOp::Contains, json!("billing"), true), &doc).unwrap());
        assert!(eval_filter(&rule("title", FilterOp::NotContains, json!("refund"), true), &doc).unwrap());
        assert!(eval_filter(&rule("tags", FilterOp::Contains, json!("p1"), true), &doc).unwrap());
        assert!(eval_filter(&rule("tags", FilterOp::NotContains, json!("p3"), true), &doc).unwrap());

        // StartsWith / EndsWith
        assert!(eval_filter(&rule("title", FilterOp::StartsWith, json!("urgent:"), true), &doc).unwrap());
        assert!(eval_filter(&rule("title", FilterOp::EndsWith, json!("Failure"), false), &doc).unwrap());

        // Numeric ordering (float & int)
        assert!(eval_filter(&rule("score", FilterOp::Gt, json!(9.0), false), &doc).unwrap());
        assert!(eval_filter(&rule("score", FilterOp::Gte, json!(9.5), false), &doc).unwrap());
        assert!(eval_filter(&rule("score", FilterOp::Lt, json!(10), false), &doc).unwrap());
        assert!(eval_filter(&rule("score", FilterOp::Lte, json!(9.5), false), &doc).unwrap());

        // Exists / NotExists
        assert!(eval_filter(&rule("status", FilterOp::Exists, json!(null), false), &doc).unwrap());
        assert!(!eval_filter(&rule("empty", FilterOp::Exists, json!(null), false), &doc).unwrap());
        assert!(eval_filter(&rule("missing", FilterOp::NotExists, json!(null), false), &doc).unwrap());

        // In
        assert!(eval_filter(&rule("status", FilterOp::In, json!(["open", "triaged"]), true), &doc).unwrap());
        assert!(!eval_filter(&rule("status", FilterOp::In, json!(["closed"]), true), &doc).unwrap());

        // Regex (linear-time, ReDoS-safe)
        assert!(eval_filter(&rule("items.0.code", FilterOp::Regex, json!("^[A-Z]{3}-[0-9]+$"), false), &doc).unwrap());
        // Pathological backtracking regex runs in linear time via Rust `regex` DFA/NFA
        let redos_doc = json!({ "text": format!("{}!", "a".repeat(5_000)) });
        assert!(!eval_filter(&rule("text", FilterOp::Regex, json!("^(a+)+$"), false), &redos_doc).unwrap());
        // Input cap enforcement (>64 KiB)
        let huge_doc = json!({ "text": "a".repeat(MAX_REGEX_INPUT_BYTES + 1) });
        assert!(eval_filter(&rule("text", FilterOp::Regex, json!("a"), false), &huge_doc).is_err());

        // All / Any / Not + depth guard (> 8 rejected)
        let combo = FilterExpr::All {
            rules: vec![
                rule("status", FilterOp::Eq, json!("Open"), false),
                FilterExpr::Any {
                    rules: vec![
                        rule("score", FilterOp::Gt, json!(100), false),
                        FilterExpr::Not {
                            rule: Box::new(rule("tags", FilterOp::Contains, json!("spam"), false)),
                        },
                    ],
                },
            ],
        };
        assert!(eval_filter(&combo, &doc).unwrap());

        let mut deep = rule("status", FilterOp::Exists, json!(null), false);
        for _ in 0..9 {
            deep = FilterExpr::Not { rule: Box::new(deep) };
        }
        assert!(eval_filter(&deep, &doc).is_err());
    }

    #[test]
    fn template_pipes_native_types_and_object_transforms() {
        let root = json!({
            "ticket": {
                "id": 42,
                "active": true,
                "title": "   Hello World From Lattice   ",
                "tags": ["a", "b"],
                "secret": "dropme",
                "old_name": "renamed-val"
            }
        });

        assert_eq!(
            render_string_template(
                "{{ticket.title | trim | lower | truncate(11)}}|{{ticket.missing | default('N/A')}}|{{ticket.tags | json}}",
                &root
            )
            .unwrap(),
            "hello world|N/A|[\"a\",\"b\"]"
        );
        assert_eq!(
            render_string_template("{{ticket.title | trim | upper}}", &root).unwrap(),
            "HELLO WORLD FROM LATTICE"
        );

        // Expansion cap (> 256 rejected)
        let too_many = "{{ticket.id}}".repeat(MAX_TEMPLATE_EXPANSIONS + 1);
        assert!(render_string_template(&too_many, &root).is_err());

        // Native JSON type preservation in TransformSpec::template
        let mut rename = BTreeMap::new();
        rename.insert("old_name".into(), "new_name".into());
        let mut defaults = BTreeMap::new();
        defaults.insert("priority".into(), json!("normal"));
        let mut set = BTreeMap::new();
        set.insert("source".into(), json!("adapter"));
        let mut template_fields = BTreeMap::new();
        template_fields.insert("slug".into(), "ticket-{{id}}-{{new_name}}".into());

        let spec = TransformSpec {
            extract_path: Some("ticket".into()),
            template: Some(json!({
                "id": "{{id}}",
                "active": "{{active}}",
                "tags": "{{tags}}",
                "title": "{{title | trim}}",
                "old_name": "{{old_name}}",
                "secret": "{{secret}}"
            })),
            omit: vec!["secret".into()],
            rename,
            defaults,
            set,
            template_fields,
            ..Default::default()
        };
        let out = apply_transform(&spec, &root).unwrap();
        assert_eq!(out["id"], json!(42)); // exact integer preserved!
        assert_eq!(out["active"], json!(true)); // exact bool preserved!
        assert_eq!(out["tags"], json!(["a", "b"])); // exact array preserved!
        assert_eq!(out["title"], json!("Hello World From Lattice"));
        assert!(out.get("secret").is_none());
        assert!(out.get("old_name").is_none());
        assert_eq!(out["new_name"], json!("renamed-val"));
        assert_eq!(out["priority"], json!("normal"));
        assert_eq!(out["source"], json!("adapter"));
        assert_eq!(out["slug"], json!("ticket-42-renamed-val"));

        // Pick keeps only selected keys
        let pick_spec = TransformSpec {
            pick: vec!["id".into(), "new_name".into()],
            ..Default::default()
        };
        let picked = apply_transform(&pick_spec, &out).unwrap();
        assert_eq!(picked, json!({ "id": 42, "new_name": "renamed-val" }));
    }

    #[test]
    fn routes_first_all_drop_and_machine_queue_ref_parsing() {
        let item = json!({ "id": "T-99", "sev": "p1", "spam": false });
        let rules = vec![
            RouteRule {
                name: "drop-spam".into(),
                when: Some(rule("spam", FilterOp::Eq, json!(true), false)),
                drop: true,
                ..Default::default()
            },
            RouteRule {
                name: "p1-local".into(),
                when: Some(rule("sev", FilterOp::Eq, json!("p1"), true)),
                target_queue: Some("agent:triage:inbox".into()),
                idempotency_template: Some("p1:{{id}}".into()),
                priority: Some(10),
                ..Default::default()
            },
            RouteRule {
                name: "p1-remote-mirror".into(),
                when: Some(rule("sev", FilterOp::Eq, json!("p1"), true)),
                target_queue: Some("laptop:tickets".into()),
                ..Default::default()
            },
        ];

        // First mode: stops after first match ("p1-local")
        let first = evaluate_routes(&rules, RouteMatchMode::First, &item).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].rule_name, "p1-local");
        assert_eq!(first[0].idempotency_key.as_deref(), Some("p1:T-99"));
        assert_eq!(
            first[0].target_queue,
            Some(MachineQueueRef {
                machine: None,
                queue: "agent:triage:inbox".into(),
            })
        );

        // All mode: fans out to both "p1-local" and "p1-remote-mirror"
        let all = evaluate_routes(&rules, RouteMatchMode::All, &item).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[1].target_queue,
            Some(MachineQueueRef {
                machine: Some("laptop".into()),
                queue: "tickets".into(),
            })
        );

        // Drop rule matches spam and halts even in All mode
        let spam = json!({ "id": "T-100", "sev": "p1", "spam": true });
        let dropped = evaluate_routes(&rules, RouteMatchMode::All, &spam).unwrap();
        assert_eq!(dropped.len(), 1);
        assert!(dropped[0].drop);

        // Machine queue ref edge cases
        assert_eq!(
            parse_machine_queue_ref("tickets").unwrap(),
            MachineQueueRef { machine: None, queue: "tickets".into() }
        );
        assert_eq!(
            parse_machine_queue_ref("local:tickets").unwrap(),
            MachineQueueRef { machine: None, queue: "tickets".into() }
        );
        assert_eq!(
            parse_machine_queue_ref("@local/tickets").unwrap(),
            MachineQueueRef { machine: None, queue: "tickets".into() }
        );
        assert_eq!(
            parse_machine_queue_ref("agent:slug:q").unwrap(),
            MachineQueueRef { machine: None, queue: "agent:slug:q".into() }
        );
        assert_eq!(
            parse_machine_queue_ref("run:r123:work").unwrap(),
            MachineQueueRef { machine: None, queue: "run:r123:work".into() }
        );
        assert_eq!(
            parse_machine_queue_ref("seat.x3m.work").unwrap(),
            MachineQueueRef { machine: None, queue: "seat.x3m.work".into() }
        );
        assert_eq!(
            parse_machine_queue_ref("seat.x3m:work").unwrap(),
            MachineQueueRef { machine: None, queue: "seat.x3m:work".into() }
        );
        assert_eq!(
            parse_machine_queue_ref("laptop:tickets").unwrap(),
            MachineQueueRef { machine: Some("laptop".into()), queue: "tickets".into() }
        );
        assert_eq!(
            parse_machine_queue_ref("@gpu-01/agent:x3m:work").unwrap(),
            MachineQueueRef { machine: Some("gpu-01".into()), queue: "agent:x3m:work".into() }
        );
    }

    #[test]
    fn template_byte_budget_prevents_amplification_oom() {
        let blob = "X".repeat(20 * 1024); // 20 KiB
        let root = json!({
            "blob": blob,
            "nested": { "payload": "Y".repeat(20 * 1024) }
        });

        // 200 exact "{{nested}}" clones = ~4 MiB > 2 MiB (even though 200 <= MAX_TEMPLATE_EXPANSIONS = 256!)
        let repeated_exact: Vec<Value> = (0..200).map(|_| json!("{{nested}}")).collect();
        let spec = TransformSpec {
            template: Some(Value::Array(repeated_exact)),
            ..Default::default()
        };
        let err = apply_transform(&spec, &root).unwrap_err();
        assert!(
            err.contains("exceeded maximum output size"),
            "expected output budget error for exact subtree amplification, got: {err}"
        );

        // String template amplification across multiple template_fields shares the 2 MiB budget too
        let mut fields = BTreeMap::new();
        for i in 0..120 {
            fields.insert(format!("f_{i}"), "{{blob}}".to_string());
        }
        let field_spec = TransformSpec {
            template_fields: fields,
            ..Default::default()
        };
        let err2 = apply_transform(&field_spec, &root).unwrap_err();
        assert!(
            err2.contains("exceeded maximum output size"),
            "expected shared output budget error across template_fields, got: {err2}"
        );
    }
}
