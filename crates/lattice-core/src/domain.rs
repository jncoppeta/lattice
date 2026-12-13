use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleRunStatus {
    Queued,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
}

impl BundleRunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Agent,
    Bundle,
    Parallel,
}

impl StepKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Bundle => "bundle",
            Self::Parallel => "parallel",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Queued,
    Running,
    Waiting,
    Passed,
    Rejected,
    Failed,
    Cancelled,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Passed => "passed",
            Self::Rejected => "rejected",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    Delegation,
    Progress,
    Completion,
    Failure,
    Clarification,
    Response,
    Escalation,
    Cancellation,
}

impl MessageType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delegation => "delegation",
            Self::Progress => "progress",
            Self::Completion => "completion",
            Self::Failure => "failure",
            Self::Clarification => "clarification",
            Self::Response => "response",
            Self::Escalation => "escalation",
            Self::Cancellation => "cancellation",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Queued,
    Delivered,
    Acknowledged,
    DeadLetter,
}

impl DeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Delivered => "delivered",
            Self::Acknowledged => "acknowledged",
            Self::DeadLetter => "dead_letter",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FidelityTier {
    NativeResume,
    ReconstructedHistory,
    SummaryOnly,
}

/// A2A-aligned content part (ADR-0013).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    File {
        name: String,
        mime_type: String,
        uri: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size_bytes: Option<u64>,
    },
    Data {
        #[serde(skip_serializing_if = "Option::is_none")]
        schema: Option<String>,
        data: Value,
    },
}

/// A2A-aligned artifact reference (ADR-0013, ADR-0014).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub artifact_id: String,
    pub name: String,
    pub mime_type: String,
    pub uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// Durable mailbox / outbox envelope (ADR-0006, ADR-0013).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DurableMessage {
    pub message_id: String,
    pub run_id: String,
    pub correlation_id: String,
    pub source_seat_id: String,
    pub destination_seat_id: String,
    #[serde(rename = "type")]
    pub msg_type: MessageType,
    pub timestamp: String,
    pub delivery_status: DeliveryStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleSummary {
    pub bundle_id: String,
    pub version: String,
    pub name: String,
    pub description: String,
    pub invocation_criteria: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveActivity {
    pub seat_id: String,
    pub phase: String,
    pub tool_kind: String,
    pub tool_detail: String,
    pub tool_seq: u64,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleGraphNode {
    pub step_id: String,
    pub branch_id: String,
    pub kind: String,
    pub status: String,
    pub seat_id: Option<String>,
    pub child_run_id: Option<String>,
    pub attempt_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_activity: Option<LiveActivity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleGraphEdge {
    pub from_step_id: String,
    pub trigger: String,
    pub to_step_id: String,
    pub is_cycle: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleGraphCycleGuard {
    pub source_step_id: String,
    pub trigger: String,
    pub target_step_id: String,
    pub iterations: i64,
    pub max_iterations: i64,
    pub on_exhausted: String,
}

/// Live Bundle Graph snapshot powering CLI & TUI visual 2D Bundle Graph view (AT-10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleGraphSnapshot {
    pub run_id: String,
    pub bundle_id: String,
    pub bundle_version: String,
    pub run_status: String,
    pub entry_step_id: String,
    pub nodes: Vec<BundleGraphNode>,
    pub edges: Vec<BundleGraphEdge>,
    pub cycle_guards: Vec<BundleGraphCycleGuard>,
}

/// Reusable machine-local inference endpoint (e.g. Ravix, Ollama, custom OpenAI/Anthropic gateway).
/// Stores ONLY the env var name (`api_key_env`), NEVER raw API keys (`SEC-04`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceEndpoint {
    pub id: String,
    #[serde(default)]
    pub label: String,
    pub base_url: String,
    /// Wire API format: `responses` | `chat` | `anthropic` | `opencode`
    #[serde(default = "default_wire_api")]
    pub wire_api: String,
    /// Name of the environment variable holding the API key/token (never the secret value itself).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Optional provider prefix used by harnesses like OpenCode (`<provider_name>/<model>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
}

fn default_wire_api() -> String {
    "responses".to_string()
}

/// Named coding harness + auth/endpoint combination (e.g. `codex`, `codex-ravix`, `opencode-ravix`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessProfile {
    /// User-chosen profile name referenced in Settings, CLI `--harness`, and Bundle YAML `roles.*.harness`.
    pub name: String,
    /// Underlying coding harness provider: `codex` | `opencode` | `claude` | `agy` | `mock`
    pub provider: String,
    /// `subscription` (native provider login) or `endpoint` (custom inference endpoint).
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    /// Registered `InferenceEndpoint.id` when `auth_mode == "endpoint"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_id: Option<String>,
    /// Optional default model ID for this profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional native CLI profile name (e.g. `codex -p <native_profile>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_profile: Option<String>,
    /// Optional extra CLI flags forwarded when invoking the harness.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
}

fn default_auth_mode() -> String {
    "subscription".to_string()
}

/// Fully resolved harness configuration ready for adapter or PTY process spawning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedHarnessConfig {
    pub profile_name: String,
    pub provider: String,
    pub auth_mode: String,
    pub endpoint: Option<InferenceEndpoint>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub native_profile: Option<String>,
    pub extra_args: Vec<String>,
}

pub const SUPPORTED_HARNESS_PROVIDERS: &[&str] = &["codex", "opencode", "claude", "agy", "mock"];
pub const SUPPORTED_WIRE_APIS: &[&str] = &["responses", "chat", "anthropic", "opencode"];
pub const BUILTIN_HARNESS_PROFILES: &[&str] = &["codex", "opencode", "mock"];

pub fn default_builtin_harness_profiles() -> Vec<HarnessProfile> {
    vec![
        HarnessProfile {
            name: "codex".to_string(),
            provider: "codex".to_string(),
            auth_mode: "subscription".to_string(),
            endpoint_id: None,
            model: None,
            native_profile: None,
            extra_args: Vec::new(),
        },
        HarnessProfile {
            name: "opencode".to_string(),
            provider: "opencode".to_string(),
            auth_mode: "subscription".to_string(),
            endpoint_id: None,
            model: None,
            native_profile: None,
            extra_args: Vec::new(),
        },
        HarnessProfile {
            name: "mock".to_string(),
            provider: "mock".to_string(),
            auth_mode: "subscription".to_string(),
            endpoint_id: None,
            model: None,
            native_profile: None,
            extra_args: Vec::new(),
        },
    ]
}

/// Resolves a harness profile name (such as `"codex"`, `"codex-ravix"`, or `"opencode"`)
/// against registered `profiles` and `endpoints`. Unknown built-in provider names fall back
/// cleanly to subscription mode for that provider.
pub fn resolve_harness_profile(
    name: &str,
    endpoints: &[InferenceEndpoint],
    profiles: &[HarnessProfile],
) -> ResolvedHarnessConfig {
    let trimmed = name.trim();
    let effective = if trimmed.is_empty() || trimmed == "default" {
        "codex"
    } else {
        trimmed
    };

    if let Some(p) = profiles.iter().find(|p| p.name == effective) {
        let ep = p
            .endpoint_id
            .as_deref()
            .and_then(|eid| endpoints.iter().find(|e| e.id == eid).cloned());
        return ResolvedHarnessConfig {
            profile_name: p.name.clone(),
            provider: p.provider.clone(),
            auth_mode: p.auth_mode.clone(),
            endpoint: ep,
            model: p.model.clone(),
            reasoning_effort: None,
            native_profile: p.native_profile.clone(),
            extra_args: p.extra_args.clone(),
        };
    }

    // Fallback: treat direct provider name (codex/opencode/claude/agy/mock) as subscription profile
    ResolvedHarnessConfig {
        profile_name: effective.to_string(),
        provider: effective.to_string(),
        auth_mode: "subscription".to_string(),
        endpoint: None,
        model: None,
        reasoning_effort: None,
        native_profile: None,
        extra_args: Vec::new(),
    }
}
