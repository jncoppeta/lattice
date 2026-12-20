use std::collections::BTreeMap;

use fjall::Keyspace;
use lattice_core::utc::UtcDateTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::transform::{
    FilterExpr, RouteMatchMode, RouteRule, TransformSpec, validate_dot_path, validate_filter_expr,
    validate_route_rules, validate_target_queue_ref, validate_transform_spec,
};
use crate::{StorageError, decode_ks_all};

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

pub const ADAPTER_PROTOCOLS: &[&str] = &["rest", "graphql", "protobuf"];
pub const ADAPTER_PAGINATION_MODES: &[&str] = &[
    "none",
    "cursor",
    "next_url",
    "page_number",
    "link_header",
];
pub const MAX_ADAPTER_PROTO_FIELDS: usize = 256;

fn default_true() -> bool {
    true
}

fn default_auth_none() -> String {
    "none".to_string()
}

fn default_pagination_mode() -> String {
    "none".to_string()
}

fn default_max_pages() -> u32 {
    1
}

fn default_cursor_location() -> String {
    "query".to_string()
}

fn default_retry_base_ms() -> u64 {
    500
}

fn default_retry_max_ms() -> u64 {
    30_000
}

fn default_retry_statuses() -> Vec<u16> {
    vec![429, 500, 502, 503, 504]
}

pub fn normalize_adapter_name(raw: &str) -> Result<String, StorageError> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err(StorageError::InvalidInput(
            "adapter name cannot be empty".into(),
        ));
    }
    if s.len() > 96 {
        return Err(StorageError::InvalidInput(
            "adapter name cannot exceed 96 characters".into(),
        ));
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid adapter name '{raw}': allowed characters are a-z, 0-9, '-', '_', '.', ':'"
        )));
    }
    Ok(s)
}

pub fn normalize_adapter_protocol(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "graphql" | "gql" => "graphql",
        "protobuf" | "proto" | "grpc" | "grpc-web" => "protobuf",
        _ => "rest",
    }
}

pub fn normalize_http_method(raw: &str) -> &'static str {
    match raw.trim().to_ascii_uppercase().as_str() {
        "GET" => "GET",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "HEAD" => "HEAD",
        _ => "POST",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ApiAdapterAuth {
    /// `"none"` | `"bearer"` | `"api_key"` | `"basic"` | `"header"`
    #[serde(default = "default_auth_none")]
    pub kind: String,
    /// Name of the write-only Vault secret holding the token/key/password (NEVER raw secret value!).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_name: Option<String>,
    /// Custom header name for `api_key` or `header` auth (default `"X-API-Key"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_name: Option<String>,
    /// Optional header prefix (e.g. `"Bearer "`, `"Token "`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Username for `basic` auth (password is read in-memory from `secret_name` in Vault).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ApiAdapterTls {
    /// Vault secret name holding a custom CA certificate bundle PEM (`kind = "ca_cert"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert_secret: Option<String>,
    /// Vault secret name holding an mTLS client certificate chain PEM (`kind = "client_cert"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert_secret: Option<String>,
    /// Vault secret name holding an mTLS client private key PEM (`kind = "client_key"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key_secret: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterPaginationConfig {
    /// `"none"` | `"cursor"` | `"next_url"` | `"page_number"` | `"link_header"`
    #[serde(default = "default_pagination_mode")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_url_path: Option<String>,
    /// Maximum pages fetched per invocation (`1..=50`).
    #[serde(default = "default_max_pages")]
    pub max_pages: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_param: Option<String>,
    /// `"query"` | `"header"` | `"body"`
    #[serde(default = "default_cursor_location")]
    pub cursor_location: String,
    #[serde(default = "default_true")]
    pub stop_on_empty: bool,
}

impl Default for AdapterPaginationConfig {
    fn default() -> Self {
        Self {
            mode: default_pagination_mode(),
            next_cursor_path: None,
            next_url_path: None,
            max_pages: default_max_pages(),
            cursor_param: None,
            cursor_location: default_cursor_location(),
            stop_on_empty: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterRetryConfig {
    /// Maximum retry attempts (`0..=10`).
    #[serde(default)]
    pub max_retries: u32,
    #[serde(default = "default_retry_base_ms")]
    pub retry_base_ms: u64,
    #[serde(default = "default_retry_max_ms")]
    pub retry_max_ms: u64,
    #[serde(default = "default_retry_statuses")]
    pub retry_statuses: Vec<u16>,
    #[serde(default = "default_true")]
    pub respect_retry_after: bool,
}

impl Default for AdapterRetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 0,
            retry_base_ms: default_retry_base_ms(),
            retry_max_ms: default_retry_max_ms(),
            retry_statuses: default_retry_statuses(),
            respect_retry_after: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterRedirectPolicy {
    #[serde(default)]
    pub follow_redirects: bool,
    /// Maximum redirect hops (`0..=5`).
    #[serde(default)]
    pub max_redirects: u32,
    #[serde(default = "default_true")]
    pub same_origin_only: bool,
}

impl Default for AdapterRedirectPolicy {
    fn default() -> Self {
        Self {
            follow_redirects: false,
            max_redirects: 0,
            same_origin_only: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiAdapterConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub origin_machine_id: String,
    /// `"rest"` | `"graphql"` | `"protobuf"`
    pub protocol: String,
    /// `"GET"` | `"POST"` | `"PUT"` | `"PATCH"` | `"DELETE"`
    pub method: String,
    /// Outbound endpoint URL (supports `http://` and `https://`, plus `{{var}}` template substitution).
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Map of `Header-Name -> vault_secret_name` injected strictly in-memory before send.
    #[serde(default)]
    pub header_secrets: BTreeMap<String, String>,
    #[serde(default)]
    pub auth: ApiAdapterAuth,
    #[serde(default)]
    pub tls: ApiAdapterTls,
    #[serde(default)]
    pub pagination: AdapterPaginationConfig,
    #[serde(default)]
    pub retry: AdapterRetryConfig,
    #[serde(default)]
    pub redirect: AdapterRedirectPolicy,
    /// Optional Protobuf field tag -> JSON field name mapping (max 256 entries).
    #[serde(default)]
    pub proto_fields: BTreeMap<u32, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// GraphQL query document (when `protocol == "graphql"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphql_query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphql_operation: Option<String>,
    /// Default request body (JSON body, GraphQL default variables, or Protobuf base64/wire spec).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_body: Option<Value>,
    /// Optional Draft 2020-12 JSON Schema validating the parsed response data before queuing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_schema: Option<Value>,
    /// Optional dot-separated path into JSON response (e.g. `"data.tickets"` or `"items"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract_path: Option<String>,
    /// When `true` and the extracted response is a JSON array, enqueue EACH item as its own job!
    #[serde(default)]
    pub split_array: bool,
    /// Declarative filter AST applied to extracted response item(s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<FilterExpr>,
    /// Declarative transform AST applied to extracted response item(s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<TransformSpec>,
    /// Declarative routing rules applied to transformed item(s).
    #[serde(default)]
    pub routes: Vec<RouteRule>,
    #[serde(default)]
    pub route_match_mode: RouteMatchMode,
    /// Destination built-in `lattice queue` name to enqueue validated response(s) into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_queue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_type: Option<String>,
    /// Optional dot-path inside each queued item (e.g. `"id"`) used as queue `idempotency_key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    /// Whether agent/adapter seats may invoke this adapter (default `true`).
    #[serde(default = "default_true")]
    pub allow_adapter_invoke: bool,
    /// Optional target machine slug for remote execution routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_machine: Option<String>,
    /// Explicit opt-in required to send Vault secrets over plaintext `http://` to non-loopback hosts.
    #[serde(default)]
    pub allow_insecure_http: bool,
    pub timeout_ms: u64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ApiAdapterUpsertInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub header_secrets: BTreeMap<String, String>,
    #[serde(default)]
    pub auth: Option<ApiAdapterAuth>,
    #[serde(default)]
    pub tls: Option<ApiAdapterTls>,
    #[serde(default)]
    pub pagination: Option<AdapterPaginationConfig>,
    #[serde(default)]
    pub retry: Option<AdapterRetryConfig>,
    #[serde(default)]
    pub redirect: Option<AdapterRedirectPolicy>,
    #[serde(default)]
    pub proto_fields: BTreeMap<u32, String>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub graphql_query: Option<String>,
    #[serde(default)]
    pub graphql_operation: Option<String>,
    #[serde(default)]
    pub default_body: Option<Value>,
    #[serde(default)]
    pub response_schema: Option<Value>,
    #[serde(default)]
    pub extract_path: Option<String>,
    #[serde(default)]
    pub split_array: bool,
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
    #[serde(default)]
    pub allow_adapter_invoke: Option<bool>,
    #[serde(default)]
    pub target_machine: Option<String>,
    #[serde(default)]
    pub allow_insecure_http: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

fn opt_clean(v: Option<&str>) -> Option<String> {
    v.map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

pub(crate) fn validate_http_header_name(name: &str) -> Result<(), StorageError> {
    if name.is_empty()
        || !name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid HTTP header name '{name}'"
        )));
    }
    Ok(())
}

fn validate_no_ctl(field: &str, val: &str) -> Result<(), StorageError> {
    if val
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || b == 0x7f || (b < 0x20 && b != b'\t'))
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid control/CRLF character in {field}"
        )));
    }
    Ok(())
}

fn validate_and_normalize_pagination(
    raw: Option<&AdapterPaginationConfig>,
) -> Result<AdapterPaginationConfig, StorageError> {
    let mut cfg = raw.cloned().unwrap_or_default();
    let mode = cfg.mode.trim().to_ascii_lowercase();
    if !ADAPTER_PAGINATION_MODES.contains(&mode.as_str()) {
        return Err(StorageError::InvalidInput(format!(
            "invalid pagination.mode '{}': expected one of {:?}",
            cfg.mode, ADAPTER_PAGINATION_MODES
        )));
    }
    cfg.mode = mode;
    cfg.max_pages = cfg.max_pages.clamp(1, 50);

    let loc = cfg.cursor_location.trim().to_ascii_lowercase();
    if !matches!(loc.as_str(), "query" | "header" | "body") {
        return Err(StorageError::InvalidInput(format!(
            "invalid pagination.cursor_location '{}': expected 'query', 'header', or 'body'",
            cfg.cursor_location
        )));
    }
    cfg.cursor_location = loc;

    cfg.next_cursor_path = opt_clean(cfg.next_cursor_path.as_deref());
    if let Some(ref p) = cfg.next_cursor_path {
        validate_dot_path(p)?;
    }
    cfg.next_url_path = opt_clean(cfg.next_url_path.as_deref());
    if let Some(ref p) = cfg.next_url_path {
        validate_dot_path(p)?;
    }
    cfg.cursor_param = opt_clean(cfg.cursor_param.as_deref());
    if let Some(ref cp) = cfg.cursor_param {
        if cp.len() > 128 {
            return Err(StorageError::InvalidInput(
                "pagination.cursor_param exceeds 128 bytes".into(),
            ));
        }
        validate_no_ctl("pagination.cursor_param", cp)?;
        if cfg.cursor_location == "header" {
            validate_http_header_name(cp)?;
        }
    }
    Ok(cfg)
}

fn validate_and_normalize_retry(
    raw: Option<&AdapterRetryConfig>,
) -> Result<AdapterRetryConfig, StorageError> {
    let mut cfg = raw.cloned().unwrap_or_default();
    cfg.max_retries = cfg.max_retries.clamp(0, 10);
    cfg.retry_base_ms = cfg.retry_base_ms.clamp(100, 60_000);
    cfg.retry_max_ms = cfg.retry_max_ms.clamp(cfg.retry_base_ms, 300_000);
    if cfg.retry_statuses.len() > 32 {
        return Err(StorageError::InvalidInput(
            "retry.retry_statuses cannot exceed 32 entries".into(),
        ));
    }
    for &st in &cfg.retry_statuses {
        if !(100..=599).contains(&st) {
            return Err(StorageError::InvalidInput(format!(
                "invalid HTTP status code {st} in retry.retry_statuses"
            )));
        }
    }
    Ok(cfg)
}

fn validate_and_normalize_redirect(
    raw: Option<&AdapterRedirectPolicy>,
) -> AdapterRedirectPolicy {
    let mut cfg = raw.cloned().unwrap_or_default();
    cfg.max_redirects = cfg.max_redirects.clamp(0, 5);
    cfg
}

fn validate_proto_fields(fields: &BTreeMap<u32, String>) -> Result<BTreeMap<u32, String>, StorageError> {
    if fields.len() > MAX_ADAPTER_PROTO_FIELDS {
        return Err(StorageError::InvalidInput(format!(
            "proto_fields count {} exceeds maximum of {MAX_ADAPTER_PROTO_FIELDS}",
            fields.len()
        )));
    }
    let mut out = BTreeMap::new();
    for (&tag, raw_name) in fields {
        if tag == 0 || tag > 536_870_911 || (19_000..=19_999).contains(&tag) {
            return Err(StorageError::InvalidInput(format!(
                "invalid protobuf field tag {tag}: must be 1..=536870911 excluding 19000..=19999"
            )));
        }
        let name = raw_name.trim();
        let valid_ident = !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid_ident {
            return Err(StorageError::InvalidInput(format!(
                "invalid protobuf field identifier '{raw_name}' for tag {tag}"
            )));
        }
        out.insert(tag, name.to_string());
    }
    Ok(out)
}

fn validate_target_machine(raw: Option<&str>) -> Result<Option<String>, StorageError> {
    let Some(s) = opt_clean(raw) else {
        return Ok(None);
    };
    if s.len() > 64
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid target_machine '{s}'"
        )));
    }
    Ok(Some(s))
}

pub fn upsert_adapter(
    ks_adapters: &Keyspace,
    default_machine_id: &str,
    input: &ApiAdapterUpsertInput,
) -> Result<ApiAdapterConfig, StorageError> {
    let name = normalize_adapter_name(&input.name)?;
    let url = input.url.trim();
    validate_no_ctl("adapter url", url)?;
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| {
            StorageError::InvalidInput("adapter url must start with http:// or https://".into())
        })?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains("{{")
        || authority.contains("}}")
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(StorageError::InvalidInput(
            "adapter url authority/host must be static (no template variables, whitespace, or userinfo '@')".into(),
        ));
    }
    let is_forbidden_hdr = |k: &str| {
        matches!(
            k.trim().to_ascii_lowercase().as_str(),
            "host" | "content-length" | "transfer-encoding" | "connection" | "te" | "upgrade"
        )
    };
    for (k, v) in &input.headers {
        validate_http_header_name(k)?;
        if is_forbidden_hdr(k) {
            return Err(StorageError::InvalidInput(format!(
                "header '{k}' cannot be overridden on an adapter"
            )));
        }
        validate_no_ctl(&format!("header '{k}'"), v)?;
    }
    for (k, sname) in &input.header_secrets {
        validate_http_header_name(k)?;
        if is_forbidden_hdr(k) {
            return Err(StorageError::InvalidInput(format!(
                "secret header '{k}' cannot override HTTP framing headers"
            )));
        }
        let _ = crate::vault_store::normalize_secret_name(sname)?;
    }
    if let Some(ref auth) = input.auth {
        if let Some(ref hn) = auth.header_name {
            validate_http_header_name(hn)?;
            if is_forbidden_hdr(hn) {
                return Err(StorageError::InvalidInput(format!(
                    "auth.header_name '{hn}' cannot override HTTP framing headers"
                )));
            }
        }
        if let Some(ref pfx) = auth.prefix {
            validate_no_ctl("auth.prefix", pfx)?;
        }
        if let Some(ref u) = auth.username {
            validate_no_ctl("auth.username", u)?;
        }
    }
    if let Some(ref ct) = input.content_type {
        validate_no_ctl("content_type", ct)?;
    }
    if let Some(ref s) = input.response_schema
        && !s.is_null()
        && !s.is_object()
    {
        return Err(StorageError::InvalidInput(
            "response_schema must be a JSON Schema object".into(),
        ));
    }
    let pagination = validate_and_normalize_pagination(input.pagination.as_ref())?;
    let retry = validate_and_normalize_retry(input.retry.as_ref())?;
    let redirect = validate_and_normalize_redirect(input.redirect.as_ref());
    let proto_fields = validate_proto_fields(&input.proto_fields)?;

    let extract_path = opt_clean(input.extract_path.as_deref());
    if let Some(ref ep) = extract_path {
        validate_dot_path(ep)?;
    }
    if let Some(ref filter) = input.filter {
        validate_filter_expr(filter)?;
    }
    if let Some(ref transform) = input.transform {
        validate_transform_spec(transform)?;
    }
    if !input.routes.is_empty() {
        validate_route_rules(&input.routes)?;
    }
    let target_queue = opt_clean(input.target_queue.as_deref());
    if let Some(ref tq) = target_queue {
        validate_target_queue_ref(tq)?;
    }
    let target_machine = validate_target_machine(input.target_machine.as_deref())?;

    let protocol = normalize_adapter_protocol(input.protocol.as_deref().unwrap_or("rest"));
    let default_method = if protocol == "graphql" || protocol == "protobuf" {
        "POST"
    } else {
        "GET"
    };
    let method = normalize_http_method(input.method.as_deref().unwrap_or(default_method));

    let existing = ks_adapters
        .get(&name)?
        .and_then(|b| serde_json::from_slice::<ApiAdapterConfig>(&b).ok());
    let now = now_rfc3339();

    let rec = ApiAdapterConfig {
        name: name.clone(),
        description: input.description.trim().to_string(),
        origin_machine_id: existing
            .as_ref()
            .map(|e| e.origin_machine_id.clone())
            .unwrap_or_else(|| default_machine_id.to_string()),
        protocol: protocol.to_string(),
        method: method.to_string(),
        url: url.to_string(),
        headers: input.headers.clone(),
        header_secrets: input.header_secrets.clone(),
        auth: input.auth.clone().unwrap_or_default(),
        tls: input.tls.clone().unwrap_or_default(),
        pagination,
        retry,
        redirect,
        proto_fields,
        content_type: opt_clean(input.content_type.as_deref()),
        graphql_query: opt_clean(input.graphql_query.as_deref()),
        graphql_operation: opt_clean(input.graphql_operation.as_deref()),
        default_body: input.default_body.clone().filter(|v| !v.is_null()),
        response_schema: input.response_schema.clone().filter(|v| v.is_object()),
        extract_path,
        split_array: input.split_array,
        filter: input.filter.clone(),
        transform: input.transform.clone(),
        routes: input.routes.clone(),
        route_match_mode: input.route_match_mode,
        target_queue,
        job_type: opt_clean(input.job_type.as_deref()),
        idempotency_field: opt_clean(input.idempotency_field.as_deref()),
        priority: input.priority.map(|p| p.clamp(-100, 100)),
        allow_adapter_invoke: input
            .allow_adapter_invoke
            .or_else(|| existing.as_ref().map(|e| e.allow_adapter_invoke))
            .unwrap_or(true),
        target_machine,
        allow_insecure_http: input.allow_insecure_http,
        timeout_ms: input.timeout_ms.unwrap_or(15_000).clamp(500, 120_000),
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };
    ks_adapters.insert(&rec.name, serde_json::to_vec(&rec)?)?;
    Ok(rec)
}

pub fn get_adapter(
    ks_adapters: &Keyspace,
    name: &str,
) -> Result<ApiAdapterConfig, StorageError> {
    let norm = normalize_adapter_name(name)?;
    let Some(bytes) = ks_adapters.get(&norm)? else {
        return Err(StorageError::NotFound(format!(
            "api adapter '{norm}' not found"
        )));
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn list_adapters(ks_adapters: &Keyspace) -> Result<Vec<ApiAdapterConfig>, StorageError> {
    let mut rows = decode_ks_all::<ApiAdapterConfig>(ks_adapters)?;
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

pub fn delete_adapter(ks_adapters: &Keyspace, name: &str) -> Result<bool, StorageError> {
    let norm = normalize_adapter_name(name)?;
    if ks_adapters.get(&norm)?.is_none() {
        return Ok(false);
    }
    ks_adapters.remove(&norm)?;
    Ok(true)
}
