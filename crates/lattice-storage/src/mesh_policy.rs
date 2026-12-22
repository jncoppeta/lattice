use fjall::Keyspace;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StorageError;

/// Dedicated key inside the Fjall `meta` keyspace.
/// Intentionally separate from `settings.json` so `settings.update` / `settings.set`
/// can never read or mutate Mesh RBAC policy state.
pub const MESH_POLICY_STORAGE_KEY: &str = "__mesh_rbac_policy_v1";

fn default_true() -> bool {
    true
}

/// Static display metadata for a single Mesh RBAC boolean feature toggle.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct MeshPolicyDescriptor {
    pub key: &'static str,
    pub label: &'static str,
    pub category: &'static str,
    pub description: &'static str,
}

/// All 17 Mesh RBAC feature policy descriptors in canonical display order.
pub const MESH_POLICY_DESCRIPTORS: &[MeshPolicyDescriptor] = &[
    MeshPolicyDescriptor {
        key: "policy_read",
        label: "Read Machine Policies",
        category: "Policy Access",
        description: "Allow Web UI and remote mesh peers to inspect this machine's policies",
    },
    MeshPolicyDescriptor {
        key: "policy_remote_update",
        label: "Allow Remote Policy Updates",
        category: "Policy Access",
        description: "Allow Web UI and remote mesh peers to toggle policies on this machine (off by default; enable locally via CLI)",
    },
    MeshPolicyDescriptor {
        key: "system_remote_upgrade",
        label: "Allow Remote CLI Upgrades",
        category: "Policy Access",
        description: "Allow linked Hub and Web UI peers to check and trigger automatic Lattice CLI upgrades on this machine",
    },
    MeshPolicyDescriptor {
        key: "panes_view",
        label: "View Panes & Terminals",
        category: "Terminals & Panes",
        description: "Allow remote mesh peers to view workspaces, tabs, panes, and attach terminal streams",
    },
    MeshPolicyDescriptor {
        key: "panes_spawn",
        label: "Spawn & Manage Panes",
        category: "Terminals & Panes",
        description: "Allow remote mesh peers to create, split, rename, and close workspaces, tabs, and panes",
    },
    MeshPolicyDescriptor {
        key: "panes_input",
        label: "Send Pane Input & Prompts",
        category: "Terminals & Panes",
        description: "Allow remote mesh peers to send keystrokes, pastes, agent launches, and pane prompts",
    },
    MeshPolicyDescriptor {
        key: "files_read",
        label: "Browse File Explorer",
        category: "File Explorer",
        description: "Allow browsing directories and inspecting file metadata in File Explorer (does not permit downloading file contents)",
    },
    MeshPolicyDescriptor {
        key: "files_write",
        label: "Modify / Delete File Explorer",
        category: "File Explorer",
        description: "Allow creating folders, renaming, and deleting files or directories in File Explorer (does not permit uploading new files)",
    },
    MeshPolicyDescriptor {
        key: "files_upload",
        label: "Upload / Send Files to Machine",
        category: "File Transfer",
        description: "Allow uploading or sending files, folders, and terminal attachments to this machine (enforced on both machine-to-machine and UI-to-machine transfers)",
    },
    MeshPolicyDescriptor {
        key: "files_download",
        label: "Download / Pull Files from Machine",
        category: "File Transfer",
        description: "Allow downloading or pulling files, previews, tickets, ZIP archives, and attachments from this machine (enforced on both machine-to-machine and UI-to-machine transfers)",
    },
    MeshPolicyDescriptor {
        key: "dags_templates",
        label: "DAGs & Templates",
        category: "Workflows & Automation",
        description: "Expose DAG library, saved DAG templates, and pane DAGs to remote mesh peers",
    },
    MeshPolicyDescriptor {
        key: "queues_expose",
        label: "Work Queues",
        category: "Workflows & Automation",
        description: "Expose work queues (push, pull, ack, nack, stats) to remote mesh peers",
    },
    MeshPolicyDescriptor {
        key: "messaging_expose",
        label: "Agent Messaging",
        category: "Workflows & Automation",
        description: "Expose durable agent messaging (send, inbox, reply, ack) to remote mesh peers",
    },
    MeshPolicyDescriptor {
        key: "loops_expose",
        label: "Loops & Flows",
        category: "Workflows & Automation",
        description: "Expose automation loops and declarative flows to remote mesh peers",
    },
    MeshPolicyDescriptor {
        key: "adapters_expose",
        label: "Adapters & Webhooks",
        category: "Workflows & Automation",
        description: "Expose API adapters and inbound webhook status/metadata to remote mesh peers",
    },
    MeshPolicyDescriptor {
        key: "traces_evals_expose",
        label: "Traces, Metrics & Evals",
        category: "Observability & Memory",
        description: "Expose traces, metrics, datasets, and eval execution to remote mesh peers",
    },
    MeshPolicyDescriptor {
        key: "memory_expose",
        label: "Memory & Transcripts",
        category: "Observability & Memory",
        description: "Expose semantic memory recall and transcripts to remote mesh peers",
    },
];

/// Simple boolean per-feature external mesh exposure policy.
///
/// Every feature defaults to `true` (ON) so existing multi-machine workflows work out of the box.
/// Disabling a toggle on Node A blocks remote mesh peers from invoking that feature on Node A,
/// while Node A can still call that feature on remote peers where it remains enabled.
///
/// Mutations are strictly local CLI-only (`lattice policy set <feature> on|off`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeshRbacPolicy {
    /// Allow Web UI and remote mesh peers to inspect this machine's policies (default ON)
    #[serde(default = "default_true")]
    pub policy_read: bool,
    /// Allow Web UI and remote mesh peers to toggle policies on this machine (ONLY toggle defaulting OFF)
    #[serde(default)]
    pub policy_remote_update: bool,
    /// Allow linked Hub and Web UI peers to check and trigger automatic Lattice CLI upgrades on this machine (default ON)
    #[serde(default = "default_true")]
    pub system_remote_upgrade: bool,
    /// Allow remote mesh peers to view workspaces, tabs, panes, and attach terminal streams
    #[serde(default = "default_true")]
    pub panes_view: bool,
    /// Allow remote mesh peers to create, split, rename, and close workspaces, tabs, and panes
    #[serde(default = "default_true")]
    pub panes_spawn: bool,
    /// Allow remote mesh peers to send keystrokes, pastes, agent launches, and pane prompts
    #[serde(default = "default_true")]
    pub panes_input: bool,
    /// Allow remote mesh peers to browse directories and inspect file metadata in File Explorer
    #[serde(default = "default_true")]
    pub files_read: bool,
    /// Allow remote mesh peers to create folders, rename, edit, or delete files in File Explorer
    #[serde(default = "default_true")]
    pub files_write: bool,
    /// Allow uploading or sending files into this machine (from Web UI or remote machines)
    #[serde(default = "default_true")]
    pub files_upload: bool,
    /// Allow downloading or pulling files out of this machine (to Web UI or remote machines)
    #[serde(default = "default_true")]
    pub files_download: bool,
    /// Expose DAG library, saved DAG templates, and pane DAGs to remote mesh peers
    #[serde(default = "default_true")]
    pub dags_templates: bool,
    /// Expose work queues (push, pull, ack, nack, stats) to remote mesh peers
    #[serde(default = "default_true")]
    pub queues_expose: bool,
    /// Expose durable agent messaging (send, inbox, reply, ack) to remote mesh peers
    #[serde(default = "default_true")]
    pub messaging_expose: bool,
    /// Expose automation loops and declarative flows to remote mesh peers
    #[serde(default = "default_true")]
    pub loops_expose: bool,
    /// Expose API adapters and inbound webhook status/metadata to remote mesh peers
    #[serde(default = "default_true")]
    pub adapters_expose: bool,
    /// Expose traces, metrics, datasets, and eval execution to remote mesh peers
    #[serde(default = "default_true")]
    pub traces_evals_expose: bool,
    /// Expose semantic memory recall and transcripts to remote mesh peers
    #[serde(default = "default_true")]
    pub memory_expose: bool,
}

impl Default for MeshRbacPolicy {
    fn default() -> Self {
        Self::all_enabled()
    }
}

impl MeshRbacPolicy {
    /// Returns the canonical default policy: 16 feature toggles enabled (`true`),
    /// with `policy_remote_update` strictly OFF (`false`).
    pub const fn all_enabled() -> Self {
        Self {
            policy_read: true,
            policy_remote_update: false,
            system_remote_upgrade: true,
            panes_view: true,
            panes_spawn: true,
            panes_input: true,
            files_read: true,
            files_write: true,
            files_upload: true,
            files_download: true,
            dags_templates: true,
            queues_expose: true,
            messaging_expose: true,
            loops_expose: true,
            adapters_expose: true,
            traces_evals_expose: true,
            memory_expose: true,
        }
    }

    /// Returns a fail-closed policy with EVERY toggle disabled (`false`).
    pub const fn all_disabled() -> Self {
        Self {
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

    /// Total number of boolean policy toggles.
    pub const fn total_count() -> usize {
        MESH_POLICY_DESCRIPTORS.len()
    }

    /// Count of currently enabled (`true`) toggles.
    pub fn enabled_count(&self) -> usize {
        MESH_POLICY_DESCRIPTORS
            .iter()
            .filter(|d| self.get_feature(d.key).unwrap_or(false))
            .count()
    }

    /// Look up the current boolean state of an exact policy feature key.
    pub fn get_feature(&self, key: &str) -> Option<bool> {
        match key.trim() {
            "policy_read" => Some(self.policy_read),
            "policy_remote_update" => Some(self.policy_remote_update),
            "system_remote_upgrade" => Some(self.system_remote_upgrade),
            "panes_view" => Some(self.panes_view),
            "panes_spawn" => Some(self.panes_spawn),
            "panes_input" => Some(self.panes_input),
            "files_read" => Some(self.files_read),
            "files_write" => Some(self.files_write),
            "files_upload" => Some(self.files_upload),
            "files_download" => Some(self.files_download),
            "dags_templates" => Some(self.dags_templates),
            "queues_expose" => Some(self.queues_expose),
            "messaging_expose" => Some(self.messaging_expose),
            "loops_expose" => Some(self.loops_expose),
            "adapters_expose" => Some(self.adapters_expose),
            "traces_evals_expose" => Some(self.traces_evals_expose),
            "memory_expose" => Some(self.memory_expose),
            _ => None,
        }
    }

    /// Set a single feature key (or `"all"`).
    ///
    /// Note: `"all"` with `enabled = true` enables all 16 regular toggles while leaving
    /// `policy_remote_update` unchanged (OFF unless explicitly enabled via `policy_remote_update on`).
    /// `"all"` with `enabled = false` locks down all 17 toggles including `policy_remote_update`.
    pub fn set_feature(&mut self, key: &str, enabled: bool) -> Result<(), String> {
        match key.trim() {
            "all" | "ALL" => {
                self.policy_read = enabled;
                if !enabled {
                    self.policy_remote_update = false;
                }
                self.system_remote_upgrade = enabled;
                self.panes_view = enabled;
                self.panes_spawn = enabled;
                self.panes_input = enabled;
                self.files_read = enabled;
                self.files_write = enabled;
                self.files_upload = enabled;
                self.files_download = enabled;
                self.dags_templates = enabled;
                self.queues_expose = enabled;
                self.messaging_expose = enabled;
                self.loops_expose = enabled;
                self.adapters_expose = enabled;
                self.traces_evals_expose = enabled;
                self.memory_expose = enabled;
                Ok(())
            }
            "policy_read" => {
                self.policy_read = enabled;
                Ok(())
            }
            "policy_remote_update" => {
                self.policy_remote_update = enabled;
                Ok(())
            }
            "system_remote_upgrade" => {
                self.system_remote_upgrade = enabled;
                Ok(())
            }
            "panes_view" => {
                self.panes_view = enabled;
                Ok(())
            }
            "panes_spawn" => {
                self.panes_spawn = enabled;
                Ok(())
            }
            "panes_input" => {
                self.panes_input = enabled;
                Ok(())
            }
            "files_read" => {
                self.files_read = enabled;
                Ok(())
            }
            "files_write" => {
                self.files_write = enabled;
                Ok(())
            }
            "files_upload" => {
                self.files_upload = enabled;
                Ok(())
            }
            "files_download" => {
                self.files_download = enabled;
                Ok(())
            }
            "dags_templates" => {
                self.dags_templates = enabled;
                Ok(())
            }
            "queues_expose" => {
                self.queues_expose = enabled;
                Ok(())
            }
            "messaging_expose" => {
                self.messaging_expose = enabled;
                Ok(())
            }
            "loops_expose" => {
                self.loops_expose = enabled;
                Ok(())
            }
            "adapters_expose" => {
                self.adapters_expose = enabled;
                Ok(())
            }
            "traces_evals_expose" => {
                self.traces_evals_expose = enabled;
                Ok(())
            }
            "memory_expose" => {
                self.memory_expose = enabled;
                Ok(())
            }
            other => {
                let valid = MESH_POLICY_DESCRIPTORS
                    .iter()
                    .map(|d| d.key)
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "unknown mesh policy feature '{other}'; valid features: all, {valid}"
                ))
            }
        }
    }

    /// Returns a JSON array of `{ key, label, category, description, enabled }` entries
    /// suitable for CLI tables and Web UI read-only rendering.
    pub fn to_entries(&self) -> Vec<Value> {
        MESH_POLICY_DESCRIPTORS
            .iter()
            .map(|d| {
                json!({
                    "key": d.key,
                    "label": d.label,
                    "category": d.category,
                    "description": d.description,
                    "enabled": self.get_feature(d.key).unwrap_or(true),
                })
            })
            .collect()
    }

    /// Returns `true` for read-only health/info/auth RPCs that remote mesh peers
    /// may always invoke regardless of boolean feature toggles.
    pub fn is_remote_always_allowed_rpc(method: &str) -> bool {
        matches!(
            method.trim(),
            "system.info" | "system.ping" | "health" | "bridge.status" | "auth.hello"
        )
    }

    /// Returns `true` for local-only administrative/secret/config mutation and multi-machine
    /// fan-out overview RPCs that are ALWAYS forbidden for remote mesh peers regardless of
    /// boolean feature toggles.
    pub fn is_remote_always_forbidden_rpc(method: &str) -> bool {
        let m = method.trim();
        matches!(
            m,
            "policy.overview"
                | "profile.apply"
                | "profile.save"
                | "profile.delete"
                | "security.lockdown"
                | "audit.tail"
                | "audit.verify"
                | "controller.kick"
                | "mesh.peers"
                | "queue.overview"
                | "queue.create"
                | "queue.delete"
                | "queue.purge"
                | "queue.pause"
                | "queue.resume"
                | "queue.dlq.replay"
                | "adapter.overview"
                | "adapter.create"
                | "adapter.upsert"
                | "adapter.delete"
                | "adapter.cursor.reset"
                | "loop.overview"
                | "loop.create"
                | "loop.upsert"
                | "loop.delete"
                | "loop.pause"
                | "loop.resume"
                | "loop.run_now"
                | "webhook.overview"
                | "webhook.create"
                | "webhook.upsert"
                | "webhook.delete"
                | "webhook.test"
                | "flow.overview"
                | "flow.apply"
                | "flow.delete"
                | "msg.overview"
                | "vault.overview"
                | "settings.get"
                | "settings.update"
                | "settings.set"
                | "memory.add"
                | "memory.pin"
                | "memory.delete"
                | "memory.prune"
                | "memory.maintain"
                | "bindings.info"
                | "harness.upsert"
                | "harness.delete"
                | "endpoint.upsert"
                | "endpoint.delete"
                | "schedule.upsert"
                | "schedule.toggle"
                | "schedule.delete"
                | "schedule.run_now"
                | "registry.register"
                | "registry.register_examples"
                | "registry.delete"
                | "registry.clear"
                | "registry.set_default"
                | "registry.rename"
                | "trace.enable"
                | "trace.disable"
                | "trace.purge"
                | "trace.prune"
                | "eval.judge.set"
                | "eval.job.create"
                | "eval.job.update"
                | "eval.job.delete"
                | "eval.template.create"
                | "eval.dataset.delete"
                | "eval.dataset.item.delete"
                | "eval.dataset.item.archive"
                | "eval.dataset.item.update"
                | "eval.score.delete"
                | "eval.score_config.archive"
                | "eval.flag.delete"
                | "eval.queue.create"
                | "eval.target.create"
                | "eval.target.upsert"
                | "eval.target.delete"
                | "eval.target.toggle"
                | "watch.global"
                | "watch.kill.schedule"
                | "watch.remove_all"
                | "watch.clear"
                | "orchestrator.switch_harness"
        ) || m.ends_with(".overview")
            || m.starts_with("vault.")
            || m.starts_with("tls.")
            || m.starts_with("secret.")
            || m.starts_with("devices.")
            || m.starts_with("machines.")
    }

    /// Maps a JSON-RPC method name to the Mesh RBAC policy key required for remote mesh peers
    /// to invoke it. Returns `None` for always-allowed read-only methods, always-forbidden
    /// local-only methods, or unknown/unmapped methods (which callers must fail-closed deny).
    pub fn required_policy_for_rpc(method: &str) -> Option<&'static str> {
        let m = method.trim();
        if m.is_empty()
            || Self::is_remote_always_allowed_rpc(m)
            || Self::is_remote_always_forbidden_rpc(m)
        {
            return None;
        }

        // Security profiles & policy read
        if matches!(m, "policy.get" | "profile.list" | "profile.get") {
            return Some("policy_read");
        }

        // Memory & transcripts (MUST be checked BEFORE `adapter.*` and `seat.*`)
        if m.starts_with("seat.transcript.")
            || m.starts_with("adapter.transcript.")
            || m.starts_with("memory.")
            || m.starts_with("transcript.")
        {
            return Some("memory_expose");
        }

        // Panes: spawn / lifecycle / layout / close / rename / move
        if matches!(
            m,
            "agent.open"
                | "agent.spawn"
                | "session.apply"
                | "pane.respawn"
                | "session.pane.respawn"
                | "session.pane.restart"
                | "session.pty.cleanup"
                | "session.pane.resize"
                | "session.tab.layout"
                | "session.pane.zoom"
                | "session.ui.set"
                | "session.workspace.open"
                | "session.workspace.new"
                | "session.workspace.create"
                | "session.workspace.split"
                | "session.workspace.close"
                | "session.workspace.delete"
                | "session.workspace.rename"
                | "session.workspace.move"
                | "session.tab.open"
                | "session.tab.new"
                | "session.tab.create"
                | "session.tab.split"
                | "session.tab.close"
                | "session.tab.delete"
                | "session.tab.rename"
                | "session.tab.move"
                | "session.pane.open"
                | "session.pane.new"
                | "session.pane.create"
                | "session.pane.split"
                | "session.pane.close"
                | "session.pane.delete"
                | "session.pane.rename"
                | "session.pane.move"
                | "session.pane.swap"
                | "session.pane.kill"
                | "workspace.open"
                | "workspace.new"
                | "workspace.create"
                | "workspace.split"
                | "workspace.close"
                | "workspace.delete"
                | "workspace.rename"
                | "workspace.move"
                | "tab.open"
                | "tab.new"
                | "tab.create"
                | "tab.split"
                | "tab.close"
                | "tab.delete"
                | "tab.rename"
                | "tab.move"
                | "seat.spawn_shell"
                | "seat.open_live_tui"
                | "seat.swap_harness"
                | "orchestrator.bootstrap"
                | "orchestrator.restart_pty"
        ) {
            return Some("panes_spawn");
        }

        // Panes: input, prompts, approvals & escalations
        if matches!(
            m,
            "agent.tell"
                | "agent.ask"
                | "agent.reply"
                | "agent.broadcast"
                | "session.pane.input"
                | "session.pane.paste"
                | "session.pane.send_text"
                | "session.pane.send_keys"
                | "session.pane.run"
                | "session.pane.message"
                | "session.pane.tell"
                | "session.pane.ask"
                | "session.pane.launch"
                | "session.pane.attach"
                | "session.pane.broadcast"
                | "session.pane.clear"
                | "session.pane.interrupt"
                | "seat.delegate"
                | "seat.spawn"
                | "seat.stop"
                | "orchestrator.chat"
                | "approval.resolve"
                | "approval.create"
                | "escalation.respond"
        ) {
            return Some("panes_input");
        }

        // Panes: view / read / inspect / focus / discovery
        if matches!(
            m,
            "agent.list"
                | "agent.roster"
                | "agent.resolve"
                | "agent.find"
                | "agent.whoami"
                | "agent.read"
                | "agent.wait"
                | "session.get"
                | "session.state"
                | "session.bootstrap"
                | "session.list"
                | "session.focus"
                | "session.workspace.list"
                | "session.workspace.get"
                | "session.workspace.focus"
                | "session.tab.list"
                | "session.tab.get"
                | "session.tab.focus"
                | "session.pane.focus"
                | "session.pane.wait"
                | "session.pane.scroll"
                | "session.pane.list"
                | "session.pane.get"
                | "session.pane.find"
                | "session.pane.status"
                | "session.pane.read"
                | "session.pane.capture"
                | "session.pane.screen"
                | "seat.list"
                | "seat.get"
                | "seat.status"
                | "seat.wait"
                | "seat.read"
                | "seat.activity"
                | "orchestrator.status"
                | "orchestrator.suggest"
                | "approval.list"
                | "escalation.list"
                | "harness.list"
                | "harness.detect"
                | "harness.models"
                | "endpoint.list"
                | "presence.list"
        ) {
            return Some("panes_view");
        }

        // DAGs, templates, bundles & read-only registry
        if m.starts_with("dag.") || m.starts_with("bundle.") || m.starts_with("registry.") {
            return Some("dags_templates");
        }

        // Files: download / pull / content read (anti-exfiltration)
        if matches!(
            m,
            "artifact.read"
                | "artifact.get"
                | "artifact.download"
                | "file.read"
                | "files.read"
                | "file.download"
                | "files.download"
                | "file.get"
                | "files.get"
        ) {
            return Some("files_download");
        }

        // Files: browse / directory metadata read (Explorer)
        if matches!(
            m,
            "artifact.list"
                | "file.list"
                | "file.stat"
                | "file.tree"
                | "file.search"
                | "file.cwd"
                | "files.list"
                | "files.stat"
                | "files.tree"
                | "files.search"
                | "files.cwd"
        ) {
            return Some("files_read");
        }

        // Policy Access: reading & remote updating of machine policies + remote CLI upgrades
        if m == "policy.get" {
            return Some("policy_read");
        }
        if matches!(m, "policy.set" | "policy.reset") {
            return Some("policy_remote_update");
        }
        if matches!(
            m,
            "system.update.status" | "system.update.check" | "system.update.install"
        ) {
            return Some("system_remote_upgrade");
        }

        // Files: upload / send into machine
        if matches!(
            m,
            "file.upload" | "files.upload" | "artifact.write" | "artifact.upload"
        ) {
            return Some("files_upload");
        }

        // Files: modify / delete / rename / move (Explorer)
        if matches!(
            m,
            "file.write"
                | "file.delete"
                | "file.mkdir"
                | "file.rename"
                | "file.move"
                | "files.write"
                | "files.delete"
                | "files.mkdir"
                | "files.rename"
                | "files.move"
        ) {
            return Some("files_write");
        }

        // Work queues
        if m.starts_with("queue.") {
            return Some("queues_expose");
        }

        // Durable agent messaging, inbox & notifications
        if m.starts_with("msg.")
            || m.starts_with("mailbox.")
            || matches!(m, "agent.inbox" | "session.pane.inbox" | "notifications.push")
        {
            return Some("messaging_expose");
        }

        // Automation loops, declarative flows, watches & read-only schedules
        if m.starts_with("loop.")
            || m.starts_with("flow.")
            || m.starts_with("watch.")
            || m.starts_with("schedule.")
        {
            return Some("loops_expose");
        }

        // Outbound API adapters & inbound webhooks
        if m.starts_with("adapter.") || m.starts_with("webhook.") {
            return Some("adapters_expose");
        }

        // Traces, metrics, datasets, scores, usage & evals
        if m.starts_with("trace.")
            || m.starts_with("eval.")
            || m.starts_with("metrics.")
            || m.starts_with("dataset.")
            || m.starts_with("score.")
            || m.starts_with("usage.")
        {
            return Some("traces_evals_expose");
        }

        None
    }

    /// Returns the slice of Mesh RBAC policy keys required for a remote mesh peer to invoke
    /// `method` (empty for always-allowed, always-forbidden, or unknown/unmapped methods).
    pub fn required_policies_for_rpc(method: &str) -> &'static [&'static str] {
        let m = method.trim();
        if m.is_empty()
            || Self::is_remote_always_allowed_rpc(m)
            || Self::is_remote_always_forbidden_rpc(m)
        {
            return &[];
        }
        if matches!(m, "watch.panes" | "watch.list_all") {
            return &["loops_expose", "panes_view"];
        }
        if matches!(
            m,
            "watch.start"
                | "watch.once"
                | "watch.set"
                | "watch.restart"
                | "watch.on"
                | "watch.enable"
                | "watch.resume"
                | "watch.toggle"
                | "watch.stop"
                | "watch.pause"
                | "watch.off"
                | "watch.remove"
                | "watch.kill.cancel"
        ) {
            return &["loops_expose", "panes_input"];
        }
        if matches!(m, "bundle.start" | "bundle.finish_step") {
            return &["dags_templates", "panes_spawn", "panes_input"];
        }
        if matches!(m, "bundle.cancel" | "bundle.delete") {
            return &["dags_templates", "panes_spawn"];
        }
        if matches!(
            m,
            "seat.open_live_tui"
                | "seat.swap_harness"
                | "seat.delegate"
                | "seat.spawn"
                | "seat.stop"
                | "orchestrator.bootstrap"
                | "orchestrator.restart_pty"
                | "escalation.respond"
                | "session.pane.respawn"
                | "pane.respawn"
        ) {
            return &["panes_spawn", "panes_input"];
        }
        if matches!(
            m,
            "eval.run" | "eval.run.start" | "eval.run.resume" | "eval.judge.calibrate"
        ) {
            return &["traces_evals_expose", "panes_spawn", "panes_input"];
        }
        match Self::required_policy_for_rpc(m) {
            Some("panes_view") => &["panes_view"],
            Some("panes_spawn") => &["panes_spawn"],
            Some("panes_input") => &["panes_input"],
            Some("files_read") => &["files_read"],
            Some("files_write") => &["files_write"],
            Some("files_upload") => &["files_upload"],
            Some("files_download") => &["files_download"],
            Some("dags_templates") => &["dags_templates"],
            Some("queues_expose") => &["queues_expose"],
            Some("messaging_expose") => &["messaging_expose"],
            Some("loops_expose") => &["loops_expose"],
            Some("adapters_expose") => &["adapters_expose"],
            Some("traces_evals_expose") => &["traces_evals_expose"],
            Some("memory_expose") => &["memory_expose"],
            Some("policy_read") => &["policy_read"],
            Some("policy_remote_update") => &["policy_remote_update"],
            Some("system_remote_upgrade") => &["system_remote_upgrade"],
            _ => &[],
        }
    }

    /// Returns `true` when `params` carries non-empty command/argument/prompt/message fields
    /// or a non-default `program` (anything other than empty, `"sh"`, or `"/bin/sh"`), including
    /// inside nested workspace/tab/pane specs (e.g. `session.apply`).
    fn params_include_pane_execution(val: &Value, depth: usize) -> bool {
        // Fail closed on pathologically deep nesting.
        if depth >= 16 {
            return true;
        }
        match val {
            Value::Object(map) => {
                for (k, v) in map {
                    match k.as_str() {
                        "args" | "command" | "prompt" | "message" | "harness" => {
                            let non_empty = match v {
                                Value::Null => false,
                                Value::String(s) => !s.trim().is_empty(),
                                Value::Array(arr) => !arr.is_empty(),
                                Value::Object(obj) => !obj.is_empty(),
                                Value::Bool(_) | Value::Number(_) => true,
                            };
                            if non_empty {
                                return true;
                            }
                        }
                        "program" => match v {
                            Value::Null => {}
                            Value::String(s) => {
                                let trimmed = s.trim();
                                if !trimmed.is_empty()
                                    && trimmed != "sh"
                                    && trimmed != "/bin/sh"
                                {
                                    return true;
                                }
                            }
                            _ => return true,
                        },
                        _ => {
                            if Self::params_include_pane_execution(v, depth + 1) {
                                return true;
                            }
                        }
                    }
                }
                false
            }
            Value::Array(arr) => arr
                .iter()
                .any(|item| Self::params_include_pane_execution(item, depth + 1)),
            _ => false,
        }
    }

    /// Parameter-aware Mesh RBAC policy requirements for remote mesh RPCs.
    ///
    /// - `session.pane.attach` ALWAYS requires `"panes_input"`, plus `"files_upload"` when
    ///   `params.files` is a non-empty array, plus `"files_read"` and `"files_upload"` when
    ///   `params.file_paths` is a non-empty array.
    /// - Spawn/create/open/apply RPCs that carry non-empty `args`, `command`, `prompt`, `message`,
    ///   or a non-default `program` (not empty / `"sh"` / `"/bin/sh"`) require BOTH
    ///   `"panes_spawn"` AND `"panes_input"` so `panes_input=off` cannot be bypassed via spawn.
    /// - `bundle.start` requires BOTH `"dags_templates"` AND `"panes_spawn"`.
    /// - All other mapped RPCs fall back to `required_policies_for_rpc(method)`.
    pub fn required_policies_for_rpc_with_params(method: &str, params: &Value) -> Vec<&'static str> {
        let m = method.trim();
        if m.is_empty()
            || Self::is_remote_always_allowed_rpc(m)
            || Self::is_remote_always_forbidden_rpc(m)
        {
            return Vec::new();
        }
        if m == "session.pane.attach" {
            let mut policies = vec!["panes_input"];
            let has_files = params
                .get("files")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| !arr.is_empty());
            let has_file_paths = params
                .get("file_paths")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| !arr.is_empty());
            let has_saved_paths = params
                .get("saved_paths")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| !arr.is_empty());
            if has_file_paths || has_saved_paths {
                policies.push("files_read");
            }
            if has_files || has_file_paths || has_saved_paths {
                policies.push("files_upload");
            }
            return policies;
        }
        if matches!(m, "bundle.start" | "bundle.finish_step") {
            return vec!["dags_templates", "panes_spawn", "panes_input"];
        }
        let is_spawn_with_optional_exec = matches!(
            m,
            "agent.open"
                | "agent.spawn"
                | "session.workspace.open"
                | "session.workspace.create"
                | "session.workspace.new"
                | "session.tab.open"
                | "session.tab.create"
                | "session.tab.new"
                | "session.pane.open"
                | "session.pane.split"
                | "session.pane.create"
                | "session.pane.new"
                | "session.pane.restart"
                | "workspace.open"
                | "workspace.create"
                | "workspace.new"
                | "tab.open"
                | "tab.create"
                | "tab.new"
                | "session.apply"
                | "seat.spawn_shell"
        );
        if is_spawn_with_optional_exec {
            let mut policies = vec!["panes_spawn"];
            if Self::params_include_pane_execution(params, 0) {
                policies.push("panes_input");
            }
            if matches!(m, "agent.open" | "agent.spawn") {
                let has_dag_template = ["template", "dag_template"].iter().any(|key| {
                    params
                        .get(*key)
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
                });
                if has_dag_template {
                    policies.push("dags_templates");
                }
            }
            return policies;
        }
        Self::required_policies_for_rpc(m).to_vec()
    }
}

/// Loads `MeshRbacPolicy` from the Fjall `meta` keyspace (defaults to all-enabled when absent).
pub fn load_mesh_policy_ks(meta: &Keyspace) -> Result<MeshRbacPolicy, StorageError> {
    match meta.get(MESH_POLICY_STORAGE_KEY)? {
        Some(bytes) => Ok(serde_json::from_slice::<MeshRbacPolicy>(&bytes)?),
        None => Ok(MeshRbacPolicy::all_enabled()),
    }
}

/// Persists `MeshRbacPolicy` into the Fjall `meta` keyspace.
pub fn save_mesh_policy_ks(
    meta: &Keyspace,
    policy: &MeshRbacPolicy,
) -> Result<(), StorageError> {
    let bytes = serde_json::to_vec(policy)?;
    meta.insert(MESH_POLICY_STORAGE_KEY, bytes)?;
    Ok(())
}

/// Resets `MeshRbacPolicy` to all-enabled (`true`) and persists it in the Fjall `meta` keyspace.
pub fn reset_mesh_policy_ks(meta: &Keyspace) -> Result<MeshRbacPolicy, StorageError> {
    let policy = MeshRbacPolicy::all_enabled();
    save_mesh_policy_ks(meta, &policy)?;
    Ok(policy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Storage;

    #[test]
    fn default_policy_enables_fifteen_features_and_keeps_remote_update_off() {
        let p = MeshRbacPolicy::default();
        assert_eq!(p, MeshRbacPolicy::all_enabled());
        assert_eq!(MeshRbacPolicy::total_count(), 17);
        assert_eq!(p.enabled_count(), 16);
        assert_eq!(MESH_POLICY_DESCRIPTORS.len(), 17);
        assert!(p.policy_read);
        assert!(p.system_remote_upgrade);
        assert!(!p.policy_remote_update);
        for d in MESH_POLICY_DESCRIPTORS {
            let expected = d.key != "policy_remote_update";
            assert_eq!(p.get_feature(d.key), Some(expected), "default for {}", d.key);
        }
    }

    #[test]
    fn partial_json_deserializes_missing_fields_with_safe_defaults() {
        let raw = json!({
            "files_write": false,
            "queues_expose": false
        });
        let p: MeshRbacPolicy = serde_json::from_value(raw).unwrap();
        assert!(!p.files_write);
        assert!(!p.queues_expose);
        assert!(p.policy_read);
        assert!(p.system_remote_upgrade);
        assert!(!p.policy_remote_update);
        assert!(p.panes_view);
        assert!(p.panes_spawn);
        assert!(p.panes_input);
        assert!(p.files_read);
        assert!(p.files_upload);
        assert!(p.files_download);
        assert!(p.dags_templates);
        assert!(p.messaging_expose);
        assert!(p.loops_expose);
        assert!(p.adapters_expose);
        assert!(p.traces_evals_expose);
        assert!(p.memory_expose);
        assert_eq!(p.enabled_count(), 14);
    }

    #[test]
    fn set_feature_supports_exact_keys_all_and_rejects_unknown() {
        let mut p = MeshRbacPolicy::all_enabled();
        p.set_feature("all", false).unwrap();
        assert_eq!(p.enabled_count(), 0);
        for d in MESH_POLICY_DESCRIPTORS {
            assert_eq!(p.get_feature(d.key), Some(false));
        }

        // Setting `all on` enables all 16 regular toggles but MUST keep policy_remote_update OFF
        p.set_feature("all", true).unwrap();
        assert_eq!(p.enabled_count(), 16);
        assert!(!p.policy_remote_update);
        assert!(p.policy_read);
        assert!(p.system_remote_upgrade);

        // Explicit toggle turns policy_remote_update ON, and `all off` turns all 17 OFF
        p.set_feature("policy_remote_update", true).unwrap();
        assert_eq!(p.enabled_count(), 17);
        assert!(p.policy_remote_update);
        p.set_feature("all", false).unwrap();
        assert_eq!(p.enabled_count(), 0);
        assert!(!p.policy_remote_update);

        p.set_feature("queues_expose", true).unwrap();
        p.set_feature("files_upload", true).unwrap();
        p.set_feature("files_download", true).unwrap();
        assert_eq!(p.get_feature("queues_expose"), Some(true));
        assert_eq!(p.get_feature("files_upload"), Some(true));
        assert_eq!(p.get_feature("files_download"), Some(true));
        assert_eq!(p.enabled_count(), 3);

        let err = p.set_feature("nonexistent_flag", true).unwrap_err();
        assert!(err.contains("unknown mesh policy feature"));

        let entries = p.to_entries();
        assert_eq!(entries.len(), 17);
        let q = entries.iter().find(|e| e["key"] == "queues_expose").unwrap();
        assert_eq!(q["enabled"], true);
        assert!(q["label"].as_str().unwrap().len() > 2);
        assert!(q["description"].as_str().unwrap().len() > 10);
        let dl = entries.iter().find(|e| e["key"] == "files_download").unwrap();
        assert_eq!(dl["category"], "File Transfer");
        assert_eq!(dl["enabled"], true);
        let pru = entries.iter().find(|e| e["key"] == "policy_remote_update").unwrap();
        assert_eq!(pru["category"], "Policy Access");
        assert_eq!(pru["enabled"], false);
    }

    #[test]
    fn rpc_method_policy_mapping_covers_all_feature_families() {
        // Unified categories across all 16 descriptors
        let allowed_categories = [
            "Policy Access",
            "Terminals & Panes",
            "File Explorer",
            "File Transfer",
            "Workflows & Automation",
            "Observability & Memory",
        ];
        for d in MESH_POLICY_DESCRIPTORS {
            assert!(
                allowed_categories.contains(&d.category),
                "unexpected category '{}' for {}",
                d.category,
                d.key
            );
        }

        // Always allowed read-only RPCs
        for m in [
            "system.info",
            "system.ping",
            "health",
            "bridge.status",
            "auth.hello",
        ] {
            assert!(MeshRbacPolicy::is_remote_always_allowed_rpc(m), "{m}");
            assert!(!MeshRbacPolicy::is_remote_always_forbidden_rpc(m), "{m}");
            assert_eq!(MeshRbacPolicy::required_policy_for_rpc(m), None, "{m}");
            assert!(MeshRbacPolicy::required_policies_for_rpc(m).is_empty(), "{m}");
        }

        // Policy Access RPC mappings
        assert_eq!(MeshRbacPolicy::required_policy_for_rpc("policy.get"), Some("policy_read"));
        assert_eq!(MeshRbacPolicy::required_policy_for_rpc("policy.set"), Some("policy_remote_update"));
        assert_eq!(MeshRbacPolicy::required_policy_for_rpc("policy.reset"), Some("policy_remote_update"));
        assert_eq!(MeshRbacPolicy::required_policy_for_rpc("system.update.status"), Some("system_remote_upgrade"));
        assert_eq!(MeshRbacPolicy::required_policy_for_rpc("system.update.check"), Some("system_remote_upgrade"));
        assert_eq!(MeshRbacPolicy::required_policy_for_rpc("system.update.install"), Some("system_remote_upgrade"));

        // Always forbidden remote RPCs (including policy.overview, mesh.peers, and all *.overview fan-out RPCs)
        for m in [
            "policy.overview",
            "mesh.peers",
            "queue.overview",
            "adapter.overview",
            "loop.overview",
            "webhook.overview",
            "flow.overview",
            "msg.overview",
            "vault.overview",
            "vault.set",
            "vault.list",
            "tls.status",
            "tls.reload",
            "settings.update",
            "settings.set",
            "secret.get",
            "bindings.info",
            "devices.list",
            "machines.list",
            "harness.upsert",
            "harness.delete",
            "endpoint.upsert",
            "endpoint.delete",
            "schedule.upsert",
            "schedule.toggle",
            "schedule.delete",
            "schedule.run_now",
            "registry.register",
            "registry.register_examples",
            "registry.delete",
            "registry.clear",
            "registry.set_default",
            "registry.rename",
            "adapter.create",
            "adapter.upsert",
            "adapter.delete",
            "adapter.cursor.reset",
            "webhook.create",
            "webhook.upsert",
            "webhook.delete",
            "webhook.test",
            "loop.create",
            "loop.upsert",
            "loop.delete",
            "loop.pause",
            "loop.resume",
            "loop.run_now",
            "flow.apply",
            "flow.delete",
            "queue.create",
            "queue.delete",
            "queue.purge",
            "queue.pause",
            "queue.resume",
            "queue.dlq.replay",
            "trace.enable",
            "trace.disable",
            "trace.purge",
            "trace.prune",
            "eval.judge.set",
            "eval.target.create",
            "eval.target.upsert",
            "eval.target.delete",
            "eval.target.toggle",
            "watch.global",
            "watch.kill.schedule",
            "watch.remove_all",
            "watch.clear",
            "orchestrator.switch_harness",
        ] {
            assert!(MeshRbacPolicy::is_remote_always_forbidden_rpc(m), "{m}");
            assert!(!MeshRbacPolicy::is_remote_always_allowed_rpc(m), "{m}");
            assert_eq!(MeshRbacPolicy::required_policy_for_rpc(m), None, "{m}");
            assert!(MeshRbacPolicy::required_policies_for_rpc(m).is_empty(), "{m}");
            assert!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(m, &json!({})).is_empty(),
                "{m}"
            );
        }

        // Unmapped / unknown methods are NOT always allowed (fail-closed)
        assert!(!MeshRbacPolicy::is_remote_always_allowed_rpc("settings.get"));
        assert_eq!(MeshRbacPolicy::required_policy_for_rpc("unknown.rpc"), None);
        assert!(!MeshRbacPolicy::is_remote_always_allowed_rpc("unknown.rpc"));

        // Exact 1:1 coverage across all 12 toggles & precedence edge cases
        let cases = [
            // panes_view
            ("session.get", "panes_view"),
            ("session.bootstrap", "panes_view"),
            ("session.workspace.focus", "panes_view"),
            ("session.tab.focus", "panes_view"),
            ("session.state", "panes_view"),
            ("session.workspace.list", "panes_view"),
            ("session.workspace.get", "panes_view"),
            ("session.tab.list", "panes_view"),
            ("session.tab.get", "panes_view"),
            ("session.pane.find", "panes_view"),
            ("session.pane.status", "panes_view"),
            ("session.pane.focus", "panes_view"),
            ("session.pane.capture", "panes_view"),
            ("session.pane.screen", "panes_view"),
            ("agent.list", "panes_view"),
            ("agent.roster", "panes_view"),
            ("agent.whoami", "panes_view"),
            ("orchestrator.suggest", "panes_view"),
            ("approval.list", "panes_view"),
            ("escalation.list", "panes_view"),
            ("harness.list", "panes_view"),
            ("harness.detect", "panes_view"),
            ("harness.models", "panes_view"),
            ("endpoint.list", "panes_view"),
            ("presence.list", "panes_view"),
            // panes_spawn
            ("agent.open", "panes_spawn"),
            ("agent.spawn", "panes_spawn"),
            ("session.apply", "panes_spawn"),
            ("session.pane.swap", "panes_spawn"),
            ("session.pane.kill", "panes_spawn"),
            ("session.pty.cleanup", "panes_spawn"),
            ("session.pane.new", "panes_spawn"),
            ("session.pane.split", "panes_spawn"),
            ("session.pane.zoom", "panes_spawn"),
            ("session.tab.layout", "panes_spawn"),
            ("session.ui.set", "panes_spawn"),
            ("session.workspace.open", "panes_spawn"),
            ("workspace.open", "panes_spawn"),
            ("tab.close", "panes_spawn"),
            ("session.pane.restart", "panes_spawn"),
            // panes_input
            ("agent.tell", "panes_input"),
            ("agent.ask", "panes_input"),
            ("agent.reply", "panes_input"),
            ("agent.broadcast", "panes_input"),
            ("session.pane.input", "panes_input"),
            ("session.pane.send_keys", "panes_input"),
            ("session.pane.tell", "panes_input"),
            ("session.pane.launch", "panes_input"),
            ("session.pane.attach", "panes_input"),
            ("session.pane.broadcast", "panes_input"),
            ("session.pane.clear", "panes_input"),
            ("session.pane.interrupt", "panes_input"),
            ("approval.resolve", "panes_input"),
            ("approval.create", "panes_input"),
            // memory_expose (checked before adapter.* / seat.*)
            ("seat.transcript.list", "memory_expose"),
            ("adapter.transcript.append", "memory_expose"),
            ("memory.search", "memory_expose"),
            ("transcript.list", "memory_expose"),
            // dags_templates
            ("dag.set", "dags_templates"),
            ("bundle.list", "dags_templates"),
            ("registry.list", "dags_templates"),
            ("registry.get", "dags_templates"),
            // files_read / files_write / files_upload / files_download
            ("artifact.list", "files_read"),
            ("file.list", "files_read"),
            ("file.stat", "files_read"),
            ("file.tree", "files_read"),
            ("file.search", "files_read"),
            ("file.cwd", "files_read"),
            ("files.list", "files_read"),
            ("files.stat", "files_read"),
            ("files.tree", "files_read"),
            ("files.search", "files_read"),
            ("files.cwd", "files_read"),
            ("artifact.read", "files_download"),
            ("artifact.get", "files_download"),
            ("artifact.download", "files_download"),
            ("file.read", "files_download"),
            ("files.read", "files_download"),
            ("file.download", "files_download"),
            ("files.download", "files_download"),
            ("file.get", "files_download"),
            ("files.get", "files_download"),
            ("file.upload", "files_upload"),
            ("files.upload", "files_upload"),
            ("artifact.write", "files_upload"),
            ("artifact.upload", "files_upload"),
            ("file.write", "files_write"),
            ("file.delete", "files_write"),
            ("file.mkdir", "files_write"),
            ("file.rename", "files_write"),
            ("file.move", "files_write"),
            ("files.write", "files_write"),
            ("files.delete", "files_write"),
            ("files.mkdir", "files_write"),
            ("files.rename", "files_write"),
            ("files.move", "files_write"),
            // queues_expose
            ("queue.push", "queues_expose"),
            // messaging_expose
            ("msg.send", "messaging_expose"),
            ("agent.inbox", "messaging_expose"),
            ("session.pane.inbox", "messaging_expose"),
            ("mailbox.poll", "messaging_expose"),
            ("notifications.push", "messaging_expose"),
            // loops_expose
            ("loop.list", "loops_expose"),
            ("flow.list", "loops_expose"),
            ("watch.status", "loops_expose"),
            ("watch.jobs", "loops_expose"),
            ("schedule.list", "loops_expose"),
            // adapters_expose
            ("adapter.invoke", "adapters_expose"),
            ("webhook.status", "adapters_expose"),
            // traces_evals_expose
            ("trace.list", "traces_evals_expose"),
            ("eval.run.list", "traces_evals_expose"),
            ("metrics.summary", "traces_evals_expose"),
            ("dataset.list", "traces_evals_expose"),
            ("score.list", "traces_evals_expose"),
            ("usage.summary", "traces_evals_expose"),
        ];
        for (method, expected) in cases {
            assert_eq!(
                MeshRbacPolicy::required_policy_for_rpc(method),
                Some(expected),
                "method {method}"
            );
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc(method),
                &[expected],
                "policies slice for {method}"
            );
        }
    }

    #[test]
    fn fjall_storage_persists_and_resets_mesh_policy() {
        let dir = tempfile::tempdir().unwrap();
        let store = Storage::open(dir.path()).unwrap();

        let initial = store.get_mesh_policy().unwrap();
        assert_eq!(initial, MeshRbacPolicy::all_enabled());

        let mut updated = initial.clone();
        updated.set_feature("files_write", false).unwrap();
        updated.set_feature("panes_input", false).unwrap();
        store.set_mesh_policy(&updated).unwrap();

        let reloaded = store.get_mesh_policy().unwrap();
        assert_eq!(reloaded, updated);
        assert!(!reloaded.files_write);
        assert!(!reloaded.panes_input);
        assert!(reloaded.panes_view);

        let reset = store.reset_mesh_policy().unwrap();
        assert_eq!(reset, MeshRbacPolicy::all_enabled());
        assert_eq!(store.get_mesh_policy().unwrap(), MeshRbacPolicy::all_enabled());
    }

    #[test]
    fn required_policies_for_rpc_with_params_enforces_compound_spawn_and_bundle_rules() {
        // Default shell / empty spawn requires only panes_spawn
        for m in [
            "agent.open",
            "agent.spawn",
            "session.workspace.open",
            "session.workspace.create",
            "session.tab.open",
            "session.tab.create",
            "session.pane.open",
            "session.pane.split",
            "session.pane.create",
            "session.pane.new",
            "session.pane.restart",
            "session.apply",
            "seat.spawn_shell",
        ] {
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(m, &json!({})),
                vec!["panes_spawn"],
                "empty params for {m}"
            );
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(
                    m,
                    &json!({ "program": "sh", "args": [], "command": "", "prompt": "   " })
                ),
                vec!["panes_spawn"],
                "default sh with empty fields for {m}"
            );
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(
                    m,
                    &json!({ "program": "/bin/sh" })
                ),
                vec!["panes_spawn"],
                "default /bin/sh for {m}"
            );

            // Non-empty args, command, prompt, message, harness, or non-default program MUST require BOTH panes_spawn AND panes_input
            for exec_params in [
                json!({ "args": ["-c", "id"] }),
                json!({ "command": "whoami" }),
                json!({ "prompt": "summarize repo" }),
                json!({ "message": "hello" }),
                json!({ "harness": "codex" }),
                json!({ "program": "bash" }),
                json!({ "program": "/usr/bin/python3" }),
            ] {
                assert_eq!(
                    MeshRbacPolicy::required_policies_for_rpc_with_params(m, &exec_params),
                    vec!["panes_spawn", "panes_input"],
                    "exec params {exec_params} for {m}"
                );
            }
        }

        // Nested spec inside session.apply also requires panes_spawn + panes_input
        let nested_apply = json!({
            "workspaces": [{
                "name": "ws1",
                "tabs": [{
                    "panes": [{ "program": "codex", "cwd": "/tmp" }]
                }]
            }]
        });
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params("session.apply", &nested_apply),
            vec!["panes_spawn", "panes_input"]
        );

        // agent.open / agent.spawn with template or dag_template also require dags_templates
        for m in ["agent.open", "agent.spawn"] {
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(
                    m,
                    &json!({ "template": "   ", "dag_template": "" })
                ),
                vec!["panes_spawn"],
                "blank template/dag_template should not require dags_templates for {m}"
            );
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(
                    m,
                    &json!({ "dag_template": "coding-pcr" })
                ),
                vec!["panes_spawn", "dags_templates"],
                "dag_template requires dags_templates for {m}"
            );
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(
                    m,
                    &json!({ "template": "coding-pcr" })
                ),
                vec!["panes_spawn", "dags_templates"],
                "template requires dags_templates for {m}"
            );
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(
                    m,
                    &json!({ "dag_template": "coding-pcr", "prompt": "implement fix" })
                ),
                vec!["panes_spawn", "panes_input", "dags_templates"],
                "dag_template + prompt requires panes_spawn + panes_input + dags_templates for {m}"
            );
        }

        // bundle.start & bundle.finish_step require dags_templates + panes_spawn + panes_input
        for m in ["bundle.start", "bundle.finish_step"] {
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(m, &json!({})),
                vec!["dags_templates", "panes_spawn", "panes_input"],
                "{m}"
            );
        }
        for m in ["bundle.cancel", "bundle.delete"] {
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(m, &json!({})),
                vec!["dags_templates", "panes_spawn"],
                "{m}"
            );
        }
        // Seat/orchestrator/respawn/escalation compound rules
        for m in [
            "seat.open_live_tui",
            "seat.swap_harness",
            "seat.delegate",
            "orchestrator.bootstrap",
            "orchestrator.restart_pty",
            "escalation.respond",
            "session.pane.respawn",
            "pane.respawn",
        ] {
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(m, &json!({})),
                vec!["panes_spawn", "panes_input"],
                "{m}"
            );
        }
        // Eval execution RPCs require traces_evals_expose + panes_spawn + panes_input
        for m in ["eval.run", "eval.run.start", "eval.run.resume", "eval.judge.calibrate"] {
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(m, &json!({})),
                vec!["traces_evals_expose", "panes_spawn", "panes_input"],
                "{m}"
            );
        }
        // Newly hardened always-forbidden remote RPCs
        for m in [
            "settings.get",
            "memory.add",
            "memory.pin",
            "memory.delete",
            "memory.prune",
            "memory.maintain",
            "eval.job.create",
            "eval.job.update",
            "eval.job.delete",
            "eval.template.create",
            "eval.dataset.delete",
            "eval.dataset.item.delete",
            "eval.dataset.item.archive",
            "eval.dataset.item.update",
            "eval.score.delete",
            "eval.score_config.archive",
            "eval.flag.delete",
            "eval.queue.create",
        ] {
            assert!(
                MeshRbacPolicy::is_remote_always_forbidden_rpc(m),
                "expected always-forbidden remote RPC: {m}"
            );
        }

        // session.pane.attach: always panes_input; +files_upload for non-empty files;
        // +files_read +files_upload for non-empty file_paths or saved_paths
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params(
                "session.pane.attach",
                &json!({ "saved_paths": ["/tmp/c.txt"] })
            ),
            vec!["panes_input", "files_read", "files_upload"]
        );
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params(
                "session.pane.attach",
                &json!({})
            ),
            vec!["panes_input"]
        );
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params(
                "session.pane.attach",
                &json!({ "files": [], "file_paths": [] })
            ),
            vec!["panes_input"]
        );
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params(
                "session.pane.attach",
                &json!({ "files": [{ "name": "a.txt", "data_b64": "aGk=" }] })
            ),
            vec!["panes_input", "files_upload"]
        );
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params(
                "session.pane.attach",
                &json!({ "file_paths": ["/tmp/a.txt"] })
            ),
            vec!["panes_input", "files_read", "files_upload"]
        );
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params(
                "session.pane.attach",
                &json!({
                    "files": [{ "name": "a.txt", "data_b64": "aGk=" }],
                    "file_paths": ["/tmp/b.txt"]
                })
            ),
            vec!["panes_input", "files_read", "files_upload"]
        );

        // watch.panes / watch.list_all require BOTH loops_expose AND panes_view
        for m in ["watch.panes", "watch.list_all"] {
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc(m),
                &["loops_expose", "panes_view"],
                "{m}"
            );
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(m, &json!({})),
                vec!["loops_expose", "panes_view"],
                "{m}"
            );
        }

        // watch.start|once|set|restart|on|enable|resume|toggle require BOTH loops_expose AND panes_input
        for m in [
            "watch.start",
            "watch.once",
            "watch.set",
            "watch.restart",
            "watch.on",
            "watch.enable",
            "watch.resume",
            "watch.toggle",
            "watch.stop",
            "watch.pause",
            "watch.off",
            "watch.remove",
            "watch.kill.cancel",
        ] {
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc(m),
                &["loops_expose", "panes_input"],
                "{m}"
            );
            assert_eq!(
                MeshRbacPolicy::required_policies_for_rpc_with_params(m, &json!({})),
                vec!["loops_expose", "panes_input"],
                "{m}"
            );
        }

        // Policy Access RPCs map to their dedicated policy toggles
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params("policy.get", &json!({})),
            vec!["policy_read"]
        );
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params("policy.set", &json!({})),
            vec!["policy_remote_update"]
        );
        assert_eq!(
            MeshRbacPolicy::required_policies_for_rpc_with_params("policy.reset", &json!({})),
            vec!["policy_remote_update"]
        );

        // Always-allowed / always-forbidden / unmapped still return empty
        assert!(
            MeshRbacPolicy::required_policies_for_rpc_with_params("auth.hello", &json!({}))
                .is_empty()
        );
        assert!(
            MeshRbacPolicy::required_policies_for_rpc_with_params("policy.overview", &json!({}))
                .is_empty()
        );
        assert!(
            MeshRbacPolicy::required_policies_for_rpc_with_params("unknown.rpc", &json!({}))
                .is_empty()
        );
    }
}
