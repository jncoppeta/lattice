//! Named Security & Permission Profiles (`work`, `lockdown`, `observer`, `pair-coding`,
//! `ci-runner`, `homelab`, `full`, and user-saved `custom:<name>`) — ADR-0024.
//!
//! Profiles bundle the 17 Mesh RBAC boolean toggles with transport, mTLS, DERP,
//! single-controller, localhost-auth, and OS sandbox defaults.
//! Mutations are strictly local-CLI-only (never remotely writable unless explicitly unlocked
//! and `lockdown` can never be weakened remotely).

use std::collections::BTreeMap;

use fjall::Keyspace;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StorageError;
use crate::mesh_policy::{MESH_POLICY_DESCRIPTORS, MESH_POLICY_STORAGE_KEY, MeshRbacPolicy};

pub const ACTIVE_PROFILE_STORAGE_KEY: &str = "__security_profile_active_v1";
pub const CUSTOM_PROFILES_STORAGE_KEY: &str = "__security_profiles_custom_v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SandboxProfileMode {
    Strict,
    #[default]
    Standard,
    Off,
}

impl SandboxProfileMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Standard => "standard",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecurityProfile {
    pub name: String,
    pub scenario: String,
    pub description: String,
    pub builtin: bool,
    pub mesh_policy: MeshRbacPolicy,
    /// Whether Tailscale public DERP (`tailcat.dev`) is allowed under this profile.
    pub allow_public_derp: bool,
    /// Require strict TLS 1.3 mTLS (disables mTLS fallback when true).
    pub mtls_required: bool,
    /// Require per-boot `host.token` / UDS / mTLS on `127.0.0.1:3478` (blocks implicit loopback admin).
    pub strict_localhost_auth: bool,
    /// Require Ed25519 signed release manifests for upgrades.
    pub require_signed_release: bool,
    /// OS sandboxing level (`strict` fails closed).
    pub sandbox_mode: SandboxProfileMode,
    /// Default single-peer pairing (true = max 1 paired UI until locally revoked).
    pub pair_once_default: bool,
    /// Default pairing window duration in seconds (300 = 5m, 0 = closed).
    pub pair_window_secs: u64,
    /// Maximum concurrent active remote UI controllers (1 = single-controller lock, 0 = none).
    pub max_active_controllers: u32,
    /// Optional default remote exposure TTL in seconds (e.g. 7200 = 2h in `work`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_remote_ttl_secs: Option<u64>,
}

fn all_off_policy() -> MeshRbacPolicy {
    MeshRbacPolicy {
        policy_read: false,
        policy_remote_update: false,
        system_remote_upgrade: false,
        panes_view: false,
        panes_spawn: false,
        panes_input: false,
        files_read: false,
        files_write: false,
        files_upload: false,
        files_download: false,
        dags_templates: false,
        queues_expose: false,
        messaging_expose: false,
        loops_expose: false,
        adapters_expose: false,
        traces_evals_expose: false,
        memory_expose: false,
    }
}

/// Returns all 7 built-in scenario security profiles in canonical order.
pub fn builtin_security_profiles() -> Vec<SecurityProfile> {
    let full_policy = MeshRbacPolicy::default(); // 16 ON, policy_remote_update OFF

    let mut homelab_policy = MeshRbacPolicy::default();
    homelab_policy.system_remote_upgrade = true;

    let mut work_policy = all_off_policy();
    work_policy.policy_read = true;
    work_policy.panes_view = true;
    work_policy.dags_templates = true;
    work_policy.traces_evals_expose = true;

    let mut observer_policy = all_off_policy();
    observer_policy.policy_read = true;
    observer_policy.panes_view = true;
    observer_policy.files_read = true;
    observer_policy.dags_templates = true;
    observer_policy.traces_evals_expose = true;
    observer_policy.memory_expose = true;

    let mut pair_coding_policy = all_off_policy();
    pair_coding_policy.policy_read = true;
    pair_coding_policy.panes_view = true;
    pair_coding_policy.panes_spawn = true;
    pair_coding_policy.panes_input = true;
    pair_coding_policy.dags_templates = true;
    pair_coding_policy.messaging_expose = true;
    pair_coding_policy.traces_evals_expose = true;
    pair_coding_policy.memory_expose = true;

    let mut ci_runner_policy = all_off_policy();
    ci_runner_policy.policy_read = true;
    ci_runner_policy.panes_view = true;
    ci_runner_policy.dags_templates = true;
    ci_runner_policy.queues_expose = true;
    ci_runner_policy.loops_expose = true;
    ci_runner_policy.traces_evals_expose = true;

    vec![
        SecurityProfile {
            name: "full".to_string(),
            scenario: "Default full-access (`lattice up` convenience)".to_string(),
            description: "Default profile for `lattice up`: all 16 remote features ON, policy_remote_update OFF, 5m pair-once single-controller lock, mTLS fallback allowed.".to_string(),
            builtin: true,
            mesh_policy: full_policy,
            allow_public_derp: true,
            mtls_required: false,
            strict_localhost_auth: false,
            require_signed_release: false,
            sandbox_mode: SandboxProfileMode::Standard,
            pair_once_default: true,
            pair_window_secs: 300,
            max_active_controllers: 1,
            default_remote_ttl_secs: None,
        },
        SecurityProfile {
            name: "homelab".to_string(),
            scenario: "Trusted personal servers / homelab".to_string(),
            description: "Full remote control + remote upgrades ON, single-controller 5m pair-once lock, standard OS sandbox, mTLS preferred with fallback notice.".to_string(),
            builtin: true,
            mesh_policy: homelab_policy,
            allow_public_derp: true,
            mtls_required: false,
            strict_localhost_auth: false,
            require_signed_release: true,
            sandbox_mode: SandboxProfileMode::Standard,
            pair_once_default: true,
            pair_window_secs: 300,
            max_active_controllers: 1,
            default_remote_ttl_secs: None,
        },
        SecurityProfile {
            name: "pair-coding".to_string(),
            scenario: "Remote interactive coding with anti-exfiltration".to_string(),
            description: "Allows remote terminal viewing, spawning, input, DAGs, and messaging while blocking all file transfers/modifications and remote upgrades; strict OS sandbox.".to_string(),
            builtin: true,
            mesh_policy: pair_coding_policy,
            allow_public_derp: true,
            mtls_required: false,
            strict_localhost_auth: true,
            require_signed_release: true,
            sandbox_mode: SandboxProfileMode::Strict,
            pair_once_default: true,
            pair_window_secs: 300,
            max_active_controllers: 1,
            default_remote_ttl_secs: Some(4 * 3600),
        },
        SecurityProfile {
            name: "observer".to_string(),
            scenario: "Read-only monitoring / demos / auditing".to_string(),
            description: "Strictly read-only remote visibility (panes, DAGs, file names, traces, memory); zero terminal input, spawning, file transfers, writes, or upgrades.".to_string(),
            builtin: true,
            mesh_policy: observer_policy,
            allow_public_derp: true,
            mtls_required: false,
            strict_localhost_auth: true,
            require_signed_release: true,
            sandbox_mode: SandboxProfileMode::Standard,
            pair_once_default: true,
            pair_window_secs: 300,
            max_active_controllers: 1,
            default_remote_ttl_secs: Some(4 * 3600),
        },
        SecurityProfile {
            name: "ci-runner".to_string(),
            scenario: "Headless automation / eval / queue worker".to_string(),
            description: "Exposes queues, loops, DAGs, traces, and pane viewing; blocks interactive shell injection (panes_input), file transfers, public DERP, and remote upgrades; requires mTLS and strict OS sandbox.".to_string(),
            builtin: true,
            mesh_policy: ci_runner_policy,
            allow_public_derp: false,
            mtls_required: true,
            strict_localhost_auth: true,
            require_signed_release: true,
            sandbox_mode: SandboxProfileMode::Strict,
            pair_once_default: true,
            pair_window_secs: 300,
            max_active_controllers: 1,
            default_remote_ttl_secs: None,
        },
        SecurityProfile {
            name: "work".to_string(),
            scenario: "Corporate / work laptop (zero public relays, fail-closed)".to_string(),
            description: "Forbids public DERP relays, enforces strict mTLS (no fallback), strict localhost auth, strict OS sandboxing, 2h remote TTL, and disables remote input/spawn/file-transfers/upgrades.".to_string(),
            builtin: true,
            mesh_policy: work_policy,
            allow_public_derp: false,
            mtls_required: true,
            strict_localhost_auth: true,
            require_signed_release: true,
            sandbox_mode: SandboxProfileMode::Strict,
            pair_once_default: true,
            pair_window_secs: 300,
            max_active_controllers: 1,
            default_remote_ttl_secs: Some(2 * 3600),
        },
        SecurityProfile {
            name: "lockdown".to_string(),
            scenario: "Emergency panic / untrusted network / travel".to_string(),
            description: "All 17 Mesh RBAC toggles OFF, zero remote controllers, pairing window closed, public DERP forbidden, strict mTLS + strict localhost auth + strict OS sandbox.".to_string(),
            builtin: true,
            mesh_policy: all_off_policy(),
            allow_public_derp: false,
            mtls_required: true,
            strict_localhost_auth: true,
            require_signed_release: true,
            sandbox_mode: SandboxProfileMode::Strict,
            pair_once_default: true,
            pair_window_secs: 0,
            max_active_controllers: 0,
            default_remote_ttl_secs: Some(0),
        },
    ]
}

pub fn normalize_profile_name(raw: &str) -> Result<String, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 48 {
        return Err("profile name must be 1..48 characters".to_string());
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
    {
        return Err("profile name may only contain [a-z0-9-_:]".to_string());
    }
    Ok(s)
}

pub fn find_builtin_profile(name: &str) -> Option<SecurityProfile> {
    let key = name.trim().to_ascii_lowercase();
    let canonical = match key.as_str() {
        "enterprise" | "corporate" => "work",
        "read-only" | "readonly" => "observer",
        "default" => "full",
        other => other,
    };
    builtin_security_profiles()
        .into_iter()
        .find(|p| p.name == canonical)
}

pub fn load_active_profile_name(meta: &Keyspace) -> String {
    match meta.get(ACTIVE_PROFILE_STORAGE_KEY.as_bytes()) {
        Ok(Some(bytes)) => String::from_utf8(bytes.to_vec())
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "full".to_string()),
        _ => "full".to_string(),
    }
}

pub fn save_active_profile_name(meta: &Keyspace, name: &str) -> Result<(), StorageError> {
    meta.insert(ACTIVE_PROFILE_STORAGE_KEY.as_bytes(), name.as_bytes())?;
    Ok(())
}

pub fn load_custom_profiles(meta: &Keyspace) -> BTreeMap<String, SecurityProfile> {
    match meta.get(CUSTOM_PROFILES_STORAGE_KEY.as_bytes()) {
        Ok(Some(bytes)) => serde_json::from_slice(&bytes).unwrap_or_default(),
        _ => BTreeMap::new(),
    }
}

pub fn save_custom_profiles(
    meta: &Keyspace,
    map: &BTreeMap<String, SecurityProfile>,
) -> Result<(), StorageError> {
    let bytes = serde_json::to_vec(map)?;
    meta.insert(CUSTOM_PROFILES_STORAGE_KEY.as_bytes(), bytes)?;
    Ok(())
}

pub fn list_all_profiles(meta: &Keyspace) -> Vec<SecurityProfile> {
    let mut out = builtin_security_profiles();
    for p in load_custom_profiles(meta).into_values() {
        out.push(p);
    }
    out
}

pub fn resolve_profile(meta: &Keyspace, name: &str) -> Option<SecurityProfile> {
    if let Some(b) = find_builtin_profile(name) {
        return Some(b);
    }
    let key = name.trim().to_ascii_lowercase();
    let custom = load_custom_profiles(meta);
    custom
        .get(&key)
        .or_else(|| custom.get(key.strip_prefix("custom:").unwrap_or(&key)))
        .cloned()
}

pub fn apply_profile(
    meta: &Keyspace,
    name: &str,
) -> Result<(SecurityProfile, MeshRbacPolicy), String> {
    let profile = resolve_profile(meta, name)
        .ok_or_else(|| format!("unknown security profile '{name}' (run `lattice profile list`)"))?;
    let policy_bytes = serde_json::to_vec(&profile.mesh_policy)
        .map_err(|e| format!("serialize mesh policy for profile '{}': {e}", profile.name))?;
    meta.insert(MESH_POLICY_STORAGE_KEY.as_bytes(), policy_bytes)
        .map_err(|e| format!("persist mesh policy for profile '{}': {e}", profile.name))?;
    save_active_profile_name(meta, &profile.name)
        .map_err(|e| format!("persist active profile name '{}': {e}", profile.name))?;
    Ok((profile.clone(), profile.mesh_policy))
}

pub fn save_current_as_custom_profile(
    meta: &Keyspace,
    raw_name: &str,
    description: Option<&str>,
    current_policy: &MeshRbacPolicy,
) -> Result<SecurityProfile, String> {
    let norm = normalize_profile_name(raw_name)?;
    if find_builtin_profile(&norm).is_some() {
        return Err(format!(
            "cannot overwrite built-in profile '{norm}'; choose a custom name"
        ));
    }
    let active_name = load_active_profile_name(meta);
    let base = resolve_profile(meta, &active_name)
        .unwrap_or_else(|| find_builtin_profile("work").unwrap());
    let custom = SecurityProfile {
        name: norm.clone(),
        scenario: "Custom user-saved profile".to_string(),
        description: description
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Custom security profile saved from active machine state.")
            .to_string(),
        builtin: false,
        mesh_policy: current_policy.clone(),
        ..base
    };
    let mut map = load_custom_profiles(meta);
    map.insert(norm, custom.clone());
    save_custom_profiles(meta, &map).map_err(|e| format!("save custom profile: {e}"))?;
    Ok(custom)
}

pub fn delete_custom_profile(meta: &Keyspace, raw_name: &str) -> Result<bool, String> {
    let norm = normalize_profile_name(raw_name)?;
    if find_builtin_profile(&norm).is_some() {
        return Err(format!("cannot delete built-in profile '{norm}'"));
    }
    let mut map = load_custom_profiles(meta);
    let removed = map.remove(&norm).is_some();
    if removed {
        save_custom_profiles(meta, &map).map_err(|e| format!("delete custom profile: {e}"))?;
    }
    Ok(removed)
}

/// Computes toggle-by-toggle drift between a profile's baseline Mesh RBAC policy
/// and the machine's current live `MeshRbacPolicy`.
pub fn profile_policy_drift(profile: &SecurityProfile, live: &MeshRbacPolicy) -> Vec<Value> {
    let mut diffs = Vec::new();
    for desc in MESH_POLICY_DESCRIPTORS {
        let expected = profile.mesh_policy.get_feature(desc.key).unwrap_or(false);
        let actual = live.get_feature(desc.key).unwrap_or(false);
        if expected != actual {
            diffs.push(json!({
                "key": desc.key,
                "label": desc.label,
                "profile_default": expected,
                "current": actual,
            }));
        }
    }
    diffs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_profiles_disable_remote_upgrade_and_work_disables_public_derp() {
        for name in ["work", "lockdown", "observer", "pair-coding", "ci-runner"] {
            let p = find_builtin_profile(name).expect("builtin profile exists");
            assert!(
                !p.mesh_policy.system_remote_upgrade,
                "profile {name} must disable system_remote_upgrade"
            );
            assert!(
                !p.mesh_policy.policy_remote_update,
                "profile {name} must disable policy_remote_update"
            );
            assert!(
                !p.mesh_policy.files_download && !p.mesh_policy.files_upload,
                "profile {name} must block remote file transfer exfiltration"
            );
        }
        let work = find_builtin_profile("work").unwrap();
        assert!(!work.allow_public_derp);
        assert!(work.mtls_required);
        assert!(work.strict_localhost_auth);
        assert_eq!(work.sandbox_mode, SandboxProfileMode::Strict);
        assert_eq!(work.max_active_controllers, 1);
        assert!(work.pair_once_default);
        assert_eq!(work.pair_window_secs, 300);

        let full = find_builtin_profile("full").unwrap();
        assert!(full.allow_public_derp);
        assert!(full.mesh_policy.system_remote_upgrade);
        assert!(full.pair_once_default);
        assert_eq!(full.pair_window_secs, 300);
        assert_eq!(full.max_active_controllers, 1);

        let lockdown = find_builtin_profile("lockdown").unwrap();
        assert_eq!(lockdown.max_active_controllers, 0);
        assert_eq!(lockdown.pair_window_secs, 0);
        for d in MESH_POLICY_DESCRIPTORS {
            assert_eq!(lockdown.mesh_policy.get_feature(d.key), Some(false));
        }
    }
}
