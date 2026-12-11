//! Single-use process and blank-session spares sharing one resource budget.
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::models::agent::AgentType;
use crate::web::event_bridge::EventEmitter;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PrewarmSettings {
    pub enabled: bool,
    pub agents: Vec<AgentType>,
    pub startup_workspaces: bool,
    pub per_key: usize,
    pub max_connections: usize,
    pub idle_secs: u64,
    pub concurrency: usize,
}

impl Default for PrewarmSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            agents: vec![
                AgentType::Codex,
                AgentType::OpenCode,
                AgentType::CodeBuddy,
                AgentType::DeepSeek,
                AgentType::Custom("atlas"),
            ],
            startup_workspaces: true,
            per_key: 1,
            max_connections: 15,
            idle_secs: 900,
            concurrency: 2,
        }
    }
}

impl PrewarmSettings {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self
            .agents
            .iter()
            .enumerate()
            .any(|(i, agent)| !supports_prewarm(*agent) || self.agents[..i].contains(agent))
        {
            return Err("Select distinct supported preconnection Agents");
        }
        if !(1..=3).contains(&self.per_key)
            || !(1..=20).contains(&self.max_connections)
            || self.per_key > self.max_connections
            || !(60..=86_400).contains(&self.idle_secs)
            || !(1..=4).contains(&self.concurrency)
            || self.concurrency > self.max_connections
        {
            return Err("Invalid preconnection limits (per key 1–3, total 1–20, idle 60–86400 seconds, concurrency 1–4)");
        }
        Ok(())
    }

    pub fn allows(&self, agent: AgentType) -> bool {
        self.enabled && self.agents.contains(&agent)
    }
}

#[derive(Clone)]
pub struct PrewarmRequest {
    pub agent_type: AgentType,
    pub working_dir: String,
    pub runtime_env: BTreeMap<String, String>,
    pub owner: String,
    pub emitter: EventEmitter,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct PoolKey {
    pub agent: AgentType,
    pub cwd: std::path::PathBuf,
    pub owner: String,
    pub fingerprint: String,
    pub launch_fingerprint: String,
    pub companion_config: String,
}

impl PrewarmRequest {
    pub(super) async fn key(&self) -> PoolKey {
        let path = std::path::PathBuf::from(&self.working_dir);
        let cwd = std::fs::canonicalize(&path).unwrap_or(path);
        let launch_fingerprint = launch_fingerprint(self.agent_type, &cwd).await;
        PoolKey {
            agent: self.agent_type,
            cwd,
            owner: self.owner.clone(),
            fingerprint: crate::commands::acp::fingerprint_config(
                self.agent_type,
                &self.runtime_env,
            ),
            launch_fingerprint,
            companion_config: String::new(),
        }
    }
}

/// Include the actual launch recipe and installed copy, plus project-local
/// startup configuration. Never reuse a process that read older project files.
async fn launch_fingerprint(agent: AgentType, cwd: &std::path::Path) -> String {
    use crate::acp::registry::{get_agent_meta, AgentDistribution};
    use sha2::{Digest, Sha256};
    let distribution = get_agent_meta(agent).distribution;
    let mut hash = Sha256::new();
    hash.update(format!("{distribution:?}"));
    let (binary, package) = match distribution {
        AgentDistribution::Npx { cmd, package, .. } => (
            crate::commands::acp::resolve_npx_command_for(agent, cmd).await,
            Some(package.rsplit_once('@').map_or(package, |(name, _)| name)),
        ),
        AgentDistribution::Binary { cmd, .. } => (
            crate::acp::binary_cache::find_best_cached_binary_for_agent(agent, cmd)
                .ok()
                .flatten()
                .map(|(path, _)| path)
                .or_else(|| crate::commands::acp::resolve_system_agent_binary_for(agent, cmd)),
            None,
        ),
        AgentDistribution::System { cmd, .. } => (
            crate::commands::acp::resolve_system_agent_binary_for(agent, cmd),
            None,
        ),
        _ => (None, None),
    };
    if let Some(binary) = binary {
        hash.update(binary.to_string_lossy().as_bytes());
        if let Ok(meta) = std::fs::metadata(&binary) {
            hash.update(meta.len().to_le_bytes());
            hash.update(format!("{:?}", meta.modified()));
        }
        if let (Some(parent), Some(package)) = (binary.parent(), package) {
            for root in [
                parent.join("node_modules").join(package),
                parent.to_path_buf(),
            ] {
                if let Ok(content) = std::fs::read(root.join("package.json")) {
                    hash.update(content);
                }
            }
        }
    }
    for dir in cwd.ancestors() {
        for name in [
            "AGENTS.md",
            "CLAUDE.md",
            "opencode.json",
            "opencode.jsonc",
            ".opencode/opencode.json",
            ".opencode/opencode.jsonc",
            ".mcp.json",
            ".codex/config.toml",
            ".codebuddy/settings.json",
            ".codebuddy/settings.local.json",
            ".dsh/config.json",
            ".dsh/config.toml",
            ".atlas/config.json",
        ] {
            let file = dir.join(name);
            hash.update(file.to_string_lossy().as_bytes());
            if let Ok(content) = std::fs::read(file) {
                hash.update(content);
            }
        }
    }
    format!("{:x}", hash.finalize())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpareKind {
    Process,
    Session,
}

pub(super) struct PoolEntry {
    pub id: String,
    pub key: PoolKey,
    pub kind: SpareKind,
    pub created: Instant,
    pub cancelled: CancellationToken,
    pub claimed: CancellationToken,
    pub bind: Option<tokio::sync::oneshot::Sender<SessionBinding>>,
}

/// History is bound only to process spares; blank sessions accept new drafts.
pub struct SessionBinding {
    pub session_id: Option<String>,
    pub mode: Option<String>,
    pub values: BTreeMap<String, String>,
}

pub(super) struct PrewarmPool {
    pub settings: PrewarmSettings,
    pub entries: HashMap<String, PoolEntry>,
    pub retry_after: HashMap<PoolKey, Instant>,
    pub session_retry_after: HashMap<PoolKey, Instant>,
    pub slots: Arc<Semaphore>,
    /// Most recently focused directory per UI owner. Startup maintenance must
    /// not displace it with a less recently used sidebar folder.
    pub focus: HashMap<String, (std::path::PathBuf, Instant)>,
}

impl Default for PrewarmPool {
    fn default() -> Self {
        let settings = PrewarmSettings::default();
        Self {
            slots: Arc::new(Semaphore::new(settings.concurrency)),
            settings,
            entries: HashMap::new(),
            focus: HashMap::new(),
            retry_after: HashMap::new(),
            session_retry_after: HashMap::new(),
        }
    }
}

pub fn supports_prewarm(agent: AgentType) -> bool {
    matches!(
        agent,
        AgentType::Codex
            | AgentType::OpenCode
            | AgentType::CodeBuddy
            | AgentType::DeepSeek
            | AgentType::Custom("atlas")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_limits() {
        let defaults = PrewarmSettings::default();
        assert_eq!(defaults.idle_secs, 900);
        assert_eq!(defaults.max_connections, 15);
        assert_eq!(defaults.concurrency, 2);
        assert!(defaults.startup_workspaces);
        assert!(defaults.validate().is_ok());
        for bad in [
            PrewarmSettings {
                per_key: 0,
                ..defaults.clone()
            },
            PrewarmSettings {
                max_connections: 21,
                ..defaults.clone()
            },
            PrewarmSettings {
                idle_secs: 0,
                ..defaults.clone()
            },
            PrewarmSettings {
                concurrency: 0,
                ..defaults.clone()
            },
            PrewarmSettings {
                max_connections: 1,
                per_key: 2,
                ..defaults.clone()
            },
            PrewarmSettings {
                max_connections: 1,
                concurrency: 2,
                ..defaults.clone()
            },
        ] {
            assert!(bad.validate().is_err());
        }
    }

    #[test]
    fn legacy_settings_get_agent_and_startup_defaults() {
        let settings: PrewarmSettings = serde_json::from_str(
            r#"{"enabled":true,"per_key":2,"max_connections":10,"idle_secs":1800,"concurrency":1}"#,
        )
        .unwrap();
        assert!(settings.startup_workspaces);
        assert_eq!(settings.agents, PrewarmSettings::default().agents);
        assert_eq!(settings.per_key, 2);
        assert_eq!(settings.concurrency, 1);
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn agent_selection_is_validated_and_enforced() {
        let mut settings = PrewarmSettings {
            agents: vec![AgentType::Codex],
            ..Default::default()
        };
        assert!(settings.allows(AgentType::Codex));
        assert!(!settings.allows(AgentType::DeepSeek));
        settings.agents.push(AgentType::Codex);
        assert!(settings.validate().is_err());
        settings.agents = vec![AgentType::ClaudeCode];
        assert!(settings.validate().is_err());
        settings.agents.clear();
        assert!(settings.validate().is_ok());
        assert!(!settings.allows(AgentType::Codex));
    }

    #[test]
    fn only_the_requested_five_agents_are_eligible() {
        for agent in [
            AgentType::Codex,
            AgentType::OpenCode,
            AgentType::CodeBuddy,
            AgentType::DeepSeek,
            AgentType::Custom("atlas"),
        ] {
            assert!(supports_prewarm(agent));
        }
        assert!(!supports_prewarm(AgentType::ClaudeCode));
        assert!(!supports_prewarm(AgentType::Custom("other")));
    }
}
