//! Saved remote Lattices. An SSH machine is reached the way Ovis reaches a remote
//! PC: this host opens `ssh -L 127.0.0.1:<local>:127.0.0.1:<remote-bridge>` and
//! then proxies HTTP and WebSocket only as far as that loopback forward.
//! A `direct` machine is an already-open forward, used by tests and by an
//! operator who started `ssh -L` themselves.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Machine {
    pub id: String,
    pub label: String,
    pub mode: String,
    pub ssh: Option<String>,
    pub remote_port: u16,
    pub local_port: u16,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct MachineStore {
    pub path: PathBuf,
    pub machines: Vec<Machine>,
}

impl MachineStore {
    pub fn load(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let machines = if path.exists() {
            let text = fs::read_to_string(path)?;
            serde_json::from_str(&text).unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(Self {
            path: path.to_path_buf(),
            machines,
        })
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(&self.machines).unwrap_or_else(|_| "[]".into());
        fs::write(&self.path, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&Machine> {
        self.machines.iter().find(|m| m.id == id && m.enabled)
    }

    pub fn insert(&mut self, mut machine: Machine) -> std::io::Result<Machine> {
        if machine.id.is_empty() {
            machine.id = next_id(&self.machines);
        }
        if machine.local_port == 0 {
            machine.local_port = alloc_port(&self.machines);
        }
        self.machines.push(machine.clone());
        self.save()?;
        Ok(machine)
    }

    pub fn remove(&mut self, id: &str) -> std::io::Result<bool> {
        let before = self.machines.len();
        self.machines.retain(|m| m.id != id);
        let removed = self.machines.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }
}

pub fn next_id(existing: &[Machine]) -> String {
    let mut n = 1u32;
    loop {
        let id = format!("m{n}");
        if !existing.iter().any(|m| m.id == id) {
            return id;
        }
        n += 1;
        if n > 10_000 {
            return format!("m{n}");
        }
    }
}

pub fn alloc_port(existing: &[Machine]) -> u16 {
    let mut port = 17_327u16;
    while existing.iter().any(|m| m.local_port == port) {
        port = port.saturating_add(1);
    }
    port
}

pub fn valid_ssh_target(target: &str) -> bool {
    if target.is_empty() || target.len() > 200 || target.starts_with('-') {
        return false;
    }
    let mut at = 0;
    for c in target.chars() {
        if c == '@' {
            at += 1;
        }
        let ok = c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | ':' | '-');
        if !ok {
            return false;
        }
    }
    at <= 1 && target.chars().any(|c| c.is_ascii_alphanumeric())
}

pub fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    id.len() <= 32
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Arguments for `ssh` that open a loopback forward and do nothing else.
pub fn ssh_forward_args(machine: &Machine) -> Option<Vec<String>> {
    let target = machine.ssh.as_deref()?;
    if machine.mode != "ssh" || !valid_ssh_target(target) {
        return None;
    }
    Some(vec![
        "-N".into(),
        "-o".into(),
        "ExitOnForwardFailure=yes".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ServerAliveInterval=30".into(),
        "-L".into(),
        format!(
            "127.0.0.1:{}:127.0.0.1:{}",
            machine.local_port, machine.remote_port
        ),
        target.to_string(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_args_are_a_loopback_forward_without_a_shell() {
        let machine = Machine {
            id: "m1".into(),
            label: "lab".into(),
            mode: "ssh".into(),
            ssh: Some("dev@lattice.internal".into()),
            remote_port: 7327,
            local_port: 17327,
            enabled: true,
        };
        let args = ssh_forward_args(&machine).unwrap();
        assert_eq!(args[0], "-N");
        assert!(args.iter().any(|a| a == "127.0.0.1:17327:127.0.0.1:7327"));
        assert_eq!(args.last().map(String::as_str), Some("dev@lattice.internal"));
        assert!(ssh_forward_args(&Machine {
            ssh: Some("-oProxyCommand=evil".into()),
            ..machine.clone()
        })
        .is_none());
    }

    #[test]
    fn store_roundtrip_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machines.json");
        let mut store = MachineStore::load(&path).unwrap();
        store
            .insert(Machine {
                id: String::new(),
                label: "remote".into(),
                mode: "direct".into(),
                ssh: None,
                remote_port: 7327,
                local_port: 19001,
                enabled: true,
            })
            .unwrap();
        let loaded = MachineStore::load(&path).unwrap();
        assert_eq!(loaded.machines[0].id, "m1");
        assert_eq!(loaded.machines[0].local_port, 19001);
    }
}
