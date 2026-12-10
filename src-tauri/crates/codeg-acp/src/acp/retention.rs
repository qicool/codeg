//! Retention for user-facing ACP connections, shared by passive release and sweep.
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::models::agent::AgentType;

pub const DEFAULT_RETENTION_SECS: u64 = 24 * 60 * 60;
pub const MAX_RETENTION_SECS: u64 = 30 * 24 * 60 * 60;
static RETENTION_SECS: AtomicU64 = AtomicU64::new(DEFAULT_RETENTION_SECS);

pub fn set_retention_secs(secs: u64) {
    RETENTION_SECS.store(secs.min(MAX_RETENTION_SECS), Ordering::Relaxed);
}

pub fn retention_secs() -> u64 {
    RETENTION_SECS.load(Ordering::Relaxed)
}

pub fn supports_retention(agent: AgentType) -> bool {
    matches!(
        agent,
        AgentType::Codex
            | AgentType::OpenCode
            | AgentType::CodeBuddy
            | AgentType::DeepSeek
            | AgentType::Custom("atlas")
    )
}

pub fn timeout_for(agent: AgentType, fallback: Duration) -> Duration {
    if supports_retention(agent) {
        Duration::from_secs(retention_secs())
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_defaults_to_a_day_and_is_scoped() {
        assert_eq!(DEFAULT_RETENTION_SECS, 86_400);
        for agent in [
            AgentType::Codex,
            AgentType::OpenCode,
            AgentType::CodeBuddy,
            AgentType::DeepSeek,
            AgentType::custom("atlas").unwrap(),
        ] {
            assert!(supports_retention(agent));
        }
        assert!(!supports_retention(AgentType::ClaudeCode));
        for id in ["other", "atlas-other", "Atlas"] {
            let agent = AgentType::custom(id).unwrap();
            assert!(!supports_retention(agent));
            assert_eq!(
                timeout_for(agent, Duration::from_secs(180)),
                Duration::from_secs(180)
            );
        }
        assert_eq!(
            timeout_for(AgentType::custom("atlas").unwrap(), Duration::ZERO),
            Duration::from_secs(retention_secs())
        );
        assert_eq!(
            timeout_for(AgentType::ClaudeCode, Duration::from_secs(180)),
            Duration::from_secs(180)
        );
    }
}
