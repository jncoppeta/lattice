//! Single Active Controller Lock & Per-Boot Loopback Host Token (ADR-0024).
//!
//! Pure-Rust parity with `web/controller-lock.mjs`:
//! 1. Generates `<runtime_dir>/host.token` (`0600`, symlink-rejected, 256-bit CSPRNG hex).
//! 2. Enforces single-controller exclusivity across remote transports (`409 CONTROLLER_OCCUPIED`
//!    for any second peer while an active controller holds a live lease).
//! 3. Provides read-only `check_if_occupied` so unauthenticated/403 callers can NEVER squat
//!    on the controller lock.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const DEFAULT_CONTROLLER_LEASE_TTL: Duration = Duration::from_secs(30);

fn random_hex(bytes: usize) -> String {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; bytes];
    rng.fill(&mut buf).expect("CSPRNG failed");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Manages `<runtime_dir>/host.token` (256-bit per-boot Bearer token).
pub struct HostTokenManager {
    token: String,
    token_path: Option<PathBuf>,
}

impl HostTokenManager {
    pub fn init(runtime_dir: Option<&Path>) -> Self {
        let token = random_hex(32);
        let mut token_path = None;
        if let Some(dir) = runtime_dir {
            let _ = lattice_core::platform::ensure_private_dir(dir);
            let p = dir.join("host.token");
            let is_symlink = std::fs::symlink_metadata(&p)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            if !is_symlink
                && lattice_core::platform::write_private_atomic(&p, format!("{token}\n").as_bytes())
                    .is_ok()
            {
                token_path = Some(p);
            }
        }
        Self { token, token_path }
    }

    pub fn token_path(&self) -> Option<&Path> {
        self.token_path.as_deref()
    }

    pub fn verify_bearer(&self, candidate: &str) -> bool {
        let trimmed = candidate.trim();
        !trimmed.is_empty() && lattice_core::constant_time_eq(trimmed.as_bytes(), self.token.as_bytes())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControllerLeaseSummary {
    pub controller_id: String,
    pub label: Option<String>,
    pub cert_fp: Option<String>,
    pub claimed_at_ms: u64,
    pub last_heartbeat_ms: u64,
    pub expires_in_ms: u64,
}

#[derive(Debug, Clone)]
struct ActiveLease {
    controller_id: String,
    label: Option<String>,
    cert_fp: Option<String>,
    lease_token: String,
    claimed_at_ms: u64,
    last_heartbeat_ms: u64,
    expires_at: Instant,
}

impl ActiveLease {
    fn summary(&self) -> ControllerLeaseSummary {
        let expires_in_ms = self
            .expires_at
            .saturating_duration_since(Instant::now())
            .as_millis() as u64;
        ControllerLeaseSummary {
            controller_id: self.controller_id.clone(),
            label: self.label.clone(),
            cert_fp: self.cert_fp.clone(),
            claimed_at_ms: self.claimed_at_ms,
            last_heartbeat_ms: self.last_heartbeat_ms,
            expires_in_ms,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ClaimResult {
    Granted {
        lease_token: String,
        summary: ControllerLeaseSummary,
    },
    Occupied {
        holder: ControllerLeaseSummary,
    },
}

/// Thread-safe single-active-controller lock.
pub struct ControllerLock {
    max_controllers: usize,
    lease_ttl: Duration,
    allow_takeover: bool,
    inner: Mutex<Option<ActiveLease>>,
}

impl ControllerLock {
    pub fn new(max_controllers: usize, lease_ttl: Duration, allow_takeover: bool) -> Self {
        Self {
            max_controllers: max_controllers.max(1),
            lease_ttl,
            allow_takeover,
            inner: Mutex::new(None),
        }
    }

    fn prune_locked(slot: &mut Option<ActiveLease>) {
        if let Some(ref lease) = *slot
            && Instant::now() > lease.expires_at
        {
            *slot = None;
        }
    }

    fn matches_owner(lease: &ActiveLease, controller_id: &str, cert_fp: Option<&str>) -> bool {
        if lease.controller_id != controller_id {
            return false;
        }
        if let (Some(lf), Some(cf)) = (lease.cert_fp.as_deref(), cert_fp)
            && lf != cf
        {
            return false;
        }
        true
    }

    /// Read-only occupancy check (NEVER auto-claims the lock).
    /// Requires the secret `lease_token` (constant-time equality) — NEVER accepts the publicly
    /// visible `controller_id` string alone as proof of ownership!
    pub fn check_if_occupied(
        &self,
        _controller_id: Option<&str>,
        cert_fp: Option<&str>,
        lease_token: Option<&str>,
    ) -> Result<(), ControllerLeaseSummary> {
        if self.max_controllers > 1 {
            return Ok(());
        }
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut slot);
        let Some(ref lease) = *slot else {
            return Ok(());
        };
        if let Some(tok) = lease_token
            && lattice_core::constant_time_eq(tok.trim().as_bytes(), lease.lease_token.as_bytes())
        {
            if let (Some(lf), Some(cf)) = (lease.cert_fp.as_deref(), cert_fp)
                && lf != cf
            {
                return Err(lease.summary());
            }
            return Ok(());
        }
        Err(lease.summary())
    }

    /// Claims or refreshes the single active controller lease.
    /// Refreshing an existing lease requires presenting the matching secret `lease_token`.
    pub fn claim(
        &self,
        controller_id: &str,
        label: Option<String>,
        cert_fp: Option<String>,
        lease_token: Option<&str>,
        force_takeover: bool,
    ) -> ClaimResult {
        let cid: String = controller_id.trim().chars().take(160).collect();
        let cid = if cid.is_empty() {
            format!("remote-{}", &random_hex(6))
        } else {
            cid
        };
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut slot);
        let now_ms = now_epoch_ms();
        let next_exp = Instant::now() + self.lease_ttl;

        if let Some(ref mut existing) = *slot {
            let token_matches = lease_token.is_some_and(|t| {
                lattice_core::constant_time_eq(t.trim().as_bytes(), existing.lease_token.as_bytes())
            });
            if token_matches && Self::matches_owner(existing, &cid, cert_fp.as_deref()) {
                existing.last_heartbeat_ms = now_ms;
                existing.expires_at = next_exp;
                if label.is_some() {
                    existing.label = label;
                }
                return ClaimResult::Granted {
                    lease_token: existing.lease_token.clone(),
                    summary: existing.summary(),
                };
            }
            if !(self.allow_takeover && force_takeover) && self.max_controllers == 1 {
                return ClaimResult::Occupied {
                    holder: existing.summary(),
                };
            }
        }

        let new_lease_token = random_hex(24);
        let lease = ActiveLease {
            controller_id: cid,
            label,
            cert_fp,
            lease_token: new_lease_token.clone(),
            claimed_at_ms: now_ms,
            last_heartbeat_ms: now_ms,
            expires_at: next_exp,
        };
        let summary = lease.summary();
        *slot = Some(lease);
        ClaimResult::Granted {
            lease_token: new_lease_token,
            summary,
        }
    }

    /// Releases the lease ONLY if the caller presents the valid secret `lease_token`.
    pub fn release(&self, _controller_id: Option<&str>, lease_token: Option<&str>) -> bool {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut slot);
        let Some(ref lease) = *slot else {
            return false;
        };
        let token_ok = lease_token.is_some_and(|t| {
            lattice_core::constant_time_eq(t.trim().as_bytes(), lease.lease_token.as_bytes())
        });
        if token_ok {
            *slot = None;
            return true;
        }
        false
    }

    /// Force-evicts any active controller lease (local operator kick).
    pub fn kick(&self) -> Option<ControllerLeaseSummary> {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut slot);
        slot.take().map(|l| l.summary())
    }

    pub fn status(&self) -> Value {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut slot);
        json!({
            "max_controllers": self.max_controllers,
            "lease_ttl_ms": self.lease_ttl.as_millis() as u64,
            "allow_takeover": self.allow_takeover,
            "occupied": slot.is_some(),
            "holder": slot.as_ref().map(|l| l.summary()),
        })
    }
}
