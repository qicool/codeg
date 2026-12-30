//! Atlas opts into context metadata and turn identities, while retaining
//! standard ACP configuration, authentication and host tools.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::grok::selectors::{
    current_grok_model_id_from_opts, parse_grok_model_specs, synthesize_grok_config_options,
};
use super::grok::usage::{grok_offline_context_window, GrokUsage};
use super::{AcpDialect, AgentTurns, BoxFuture, DialectState, RawFrame, SelectorFlag, SharedState, TurnFrame};
use crate::acp::session_state::SessionState;
use crate::acp::types::{GrokModelSpec, SessionConfigKindInfo};

pub struct Atlas;

#[derive(Default)]
pub(super) struct AtlasMemory {
    usage: GrokUsage,
    turns: AgentTurns,
}

impl AtlasMemory {
    fn step(&mut self, frame: &RawFrame<'_>) -> Option<(u64, u64)> {
        if frame.method != "session/update" {
            return None;
        }
        if frame.session_update_kind() == Some("usage_update") {
            let update = frame.params.get("update")?;
            self.usage.observe_standard(update.get("used")?.as_u64()?, update.get("size")?.as_u64()?);
            return None;
        }
        self.usage.step(frame)
    }
}

impl AcpDialect for Atlas {
    fn selector_flag(&self, flag: SelectorFlag) -> bool {
        matches!(flag, SelectorFlag::ReadsSessionMeta | SelectorFlag::CapturesLoadModels)
    }

    fn turn_frame(&self, frame: &RawFrame<'_>) -> Option<TurnFrame> {
        super::grok::turns::grok_turn_frame(frame)
    }

    fn agent_turns<'m>(&self, memory: &'m mut DialectState) -> Option<&'m mut AgentTurns> {
        Some(&mut memory.get_or_default::<AtlasMemory>().turns)
    }

    fn response_prompt_id(&self, meta: Option<&Map<String, Value>>) -> Option<String> {
        super::grok::turns::grok_response_prompt_id(meta)
    }

    fn live_usage(&self, frame: &RawFrame<'_>, memory: &mut DialectState) -> Option<(u64, u64)> {
        let session_id = frame.params.get("sessionId")?.as_str()?;
        let reading = memory.get_or_default::<AtlasMemory>().step(frame)?;
        record_context_usage(session_id, reading);
        Some(reading)
    }

    fn turn_window_usage<'a>(
        &'a self,
        state: &'a SharedState,
        memory: &'a mut DialectState,
    ) -> Option<BoxFuture<'a, Option<(u64, u64)>>> {
        Some(Box::pin(async move {
            let window = current_context_window(state).await;
            let reading = memory.get_or_default::<AtlasMemory>().usage.turn_started(window)?;
            if let Some(session_id) = state.read().await.external_id.as_deref() {
                record_context_usage(session_id, reading);
            }
            Some(reading)
        }))
    }
}

pub(crate) fn remember_context(
    state: &mut SessionState,
    meta: Option<&Map<String, Value>>,
    models: Option<&Value>,
) {
    // Forks can reuse state. Missing metadata must clear the parent's values.
    state.atlas_context_model = models
        .and_then(|models| models.get("currentModelId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            synthesize_grok_config_options(meta, &HashMap::new(), None)
                .and_then(|opts| current_grok_model_id_from_opts(&opts))
        });
    state.grok_model_specs = models.map(|models| parse_grok_model_specs(Some(models)));
}

pub(crate) fn context_metadata_home(home: Option<PathBuf>) -> PathBuf {
    home.unwrap_or_default().join(".atlas")
}

pub(crate) async fn current_context_window(state: &SharedState) -> Option<u64> {
    let (model, reported) = {
        let state = state.read().await;
        let options = state.config_options.as_deref().unwrap_or_default();
        let model = options.iter().find_map(|option| {
            if option.category.as_deref() != Some("model") {
                return None;
            }
            match &option.kind {
                SessionConfigKindInfo::Select(select) => Some(select.current_value.clone()),
                _ => None,
            }
        })
        .or_else(|| current_grok_model_id_from_opts(options))
        .or_else(|| state.atlas_context_model.clone())?;
        let reported = state.grok_model_specs.as_ref()
            .and_then(|specs| specs.get(&model))
            .and_then(|spec: &GrokModelSpec| spec.context_window);
        (model, reported)
    };
    reported.or_else(|| grok_offline_context_window(&model, &context_metadata_home(dirs::home_dir())))
}

pub(crate) fn queue_context_usage_in(
    root: &Path,
    session_id: &str,
    (used, size): (u64, u64),
) -> tokio::sync::oneshot::Receiver<()> {
    crate::acp_transcript::record_entry_in(
        root, "atlas", session_id, crate::acp_transcript::EntryKind::Update,
        serde_json::json!({"sessionUpdate": "usage_update", "used": used, "size": size}),
    )
}

fn record_context_usage(session_id: &str, reading: (u64, u64)) {
    drop(queue_context_usage_in(&crate::paths::codeg_acp_transcripts_root(), session_id, reading));
}

pub(crate) fn belongs_to_session(frame: &RawFrame<'_>, session_id: &str) -> bool {
    frame.params.get("sessionId").and_then(Value::as_str) == Some(session_id)
}

#[cfg(test)]
#[path = "atlas_tests.rs"]
mod tests;
