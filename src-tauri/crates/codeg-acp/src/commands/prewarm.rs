//! Server-side prefill: no browser needs to be open to prepare common projects.
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::acp::manager::ConnectionManager;
use crate::acp::prewarm::PrewarmRequest;
use crate::commands::acp::{build_session_runtime_env, verify_agent_installed};
use crate::db::service::folder_service;
use crate::db::AppDatabase;
use crate::models::agent::AgentType;
use crate::models::FolderDetail;
use crate::web::event_bridge::EventEmitter;

const COMMON_WORKSPACE_LIMIT: usize = 3;
const WEB_OWNER: &str = "web";

fn select_workspaces(
    mut folders: Vec<FolderDetail>,
    focus: Option<PathBuf>,
    startup: bool,
) -> Vec<(PathBuf, Option<AgentType>)> {
    folders.sort_by(|a, b| {
        b.last_opened_at
            .cmp(&a.last_opened_at)
            .then(b.id.cmp(&a.id))
    });
    let mut selected = Vec::new();
    if let Some(cwd) = focus.filter(|cwd| cwd.is_dir()) {
        let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
        selected.push((cwd, None));
    }
    if startup {
        for folder in folders {
            let path = PathBuf::from(folder.path);
            if !path.is_dir() {
                continue;
            }
            let cwd = std::fs::canonicalize(&path).unwrap_or(path);
            if let Some((_, preferred)) = selected.iter_mut().find(|(path, _)| *path == cwd) {
                *preferred = folder.default_agent_type;
                continue;
            }
            if selected.len() < COMMON_WORKSPACE_LIMIT {
                selected.push((cwd, folder.default_agent_type));
            }
        }
    }
    selected
}

/// Runs after the broker and lifecycle subscriber are installed. Each pass
/// re-reads Agent config, so expired or claimed spares are replenished safely.
#[codeg_macros::boxed_async]
pub async fn common_workspace_prewarm_task(
    manager: ConnectionManager,
    db: AppDatabase,
    data_dir: PathBuf,
    emitter: EventEmitter,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let settings = manager.prewarm_settings().await;
        if !settings.enabled || settings.agents.is_empty() {
            continue;
        }
        let focus = manager.focused_prewarm_workspace(WEB_OWNER).await;
        let folders = if settings.startup_workspaces {
            match folder_service::list_open_folder_details(&db.conn).await {
                Ok(folders) => folders,
                Err(err) => {
                    tracing::warn!(target: "codeg_lib::commands::prewarm", "[ACP] failed to read common prewarm workspaces: {err}");
                    continue;
                }
            }
        } else {
            Vec::new()
        };
        let workspaces = select_workspaces(folders, focus, settings.startup_workspaces);
        let directories: Vec<_> = workspaces.iter().map(|(cwd, _)| cwd.clone()).collect();
        manager
            .retain_prewarm_workspaces(WEB_OWNER, &directories)
            .await;
        if workspaces.is_empty() {
            continue;
        }
        let workspaces: Vec<_> = workspaces
            .into_iter()
            .map(|(cwd, preferred)| {
                let mut agents = settings.agents.clone();
                agents.sort_by_key(|agent| Some(*agent) != preferred);
                (cwd, agents)
            })
            .collect();
        let mut environments = HashMap::new();
        // Give each directory its preferred Agent before filling other types.
        // Start the first initializer without waiting for every Agent's probe.
        for round in 0..settings.agents.len() {
            for (cwd, agents) in &workspaces {
                let agent_type = agents[round];
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    environments.entry(agent_type)
                {
                    // No downloads, authentication prompts or conversation rows.
                    let env = if verify_agent_installed(agent_type).await.is_ok() {
                        build_session_runtime_env(&db, agent_type, None, &data_dir)
                            .await
                            .ok()
                    } else {
                        None
                    };
                    entry.insert(env);
                }
                let Some(Some(runtime_env)) = environments.get(&agent_type) else {
                    continue;
                };
                manager
                    .ensure_prewarm(PrewarmRequest {
                        agent_type,
                        working_dir: crate::paths::simplify_verbatim_path(cwd)
                            .to_string_lossy()
                            .into_owned(),
                        runtime_env: runtime_env.clone(),
                        owner: WEB_OWNER.into(),
                        emitter: emitter.clone(),
                    })
                    .await;
            }
        }
    }
}
