use super::*;
use agent_client_protocol::{Dispatch, UntypedMessage};
use std::sync::Arc;
use tokio::sync::RwLock;
use crate::models::AgentType;

fn uses_grok_context_metadata(agent: AgentType) -> bool {
    matches!(agent, AgentType::Grok | AgentType::Custom("atlas"))
}

fn grok_live_usage_step(
    dispatch: &Dispatch, agent: AgentType, window: Option<u64>, last: Option<(u64, u64)>,
) -> Option<(u64, u64)> {
    if !uses_grok_context_metadata(agent) {
        return None;
    }
    let Dispatch::Notification(message) = dispatch else { return None; };
    let mut memory = AtlasMemory::default();
    let _ = memory.usage.turn_started(window);
    if let Some((used, size)) = last {
        memory.usage.observe_standard(used, size);
    }
    memory.step(&RawFrame { method: message.method(), params: message.params() })
}

#[derive(Default)]
struct CodeBuddyLiveState {
    grok_turn_context_window: Option<u64>,
}
fn context_metadata_usage_step(
    dispatch: &Dispatch, agent: AgentType, session_id: &str, state: &CodeBuddyLiveState,
) -> Option<(u64, u64)> {
    let Dispatch::Notification(message) = dispatch else { return None; };
    if !belongs_to_session(&RawFrame { method: message.method(), params: message.params() }, session_id) {
        return None;
    }
    grok_live_usage_step(dispatch, agent, state.grok_turn_context_window, None)
}

fn atlas_usage_frame(method: &str, session_id: &str, tokens: serde_json::Value) -> Dispatch {
    Dispatch::Notification(UntypedMessage::new(method, serde_json::json!({
        "sessionId": session_id,
        "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}},
        "_meta": {"totalTokens": tokens},
    })).unwrap())
}

#[test]
fn atlas_context_metadata_is_scoped_and_deduped() {
    let atlas = AgentType::Custom("atlas");
    let frame = atlas_usage_frame("session/update", "s", serde_json::json!(3740));
    assert!(uses_grok_context_metadata(AgentType::Grok));
    assert!(!uses_grok_context_metadata(AgentType::Custom("other")));
    assert_eq!(grok_live_usage_step(&frame, atlas, Some(1_000_000), None), Some((3740, 1_000_000)));
    assert_eq!(grok_live_usage_step(&frame, atlas, Some(1_000_000), Some((3740, 1_000_000))), None);
    assert_eq!(grok_live_usage_step(&frame, atlas, Some(272_000), Some((3740, 1_000_000))), Some((3740, 272_000)));
    assert_eq!(grok_live_usage_step(&frame, atlas, None, None), Some((3740, 0)));
    assert_eq!(grok_live_usage_step(&frame, AgentType::Custom("other"), Some(1_000_000), None), None);
    for tokens in [serde_json::json!(0), serde_json::json!(-1), serde_json::json!("3740"), serde_json::Value::Null] {
        assert_eq!(grok_live_usage_step(&atlas_usage_frame("session/update", "s", tokens), atlas, Some(1_000_000), None), None);
    }
    assert_eq!(grok_live_usage_step(&atlas_usage_frame("other/update", "s", serde_json::json!(3740)), atlas, Some(1_000_000), None), None);
    let native = Dispatch::Notification(UntypedMessage::new("session/update", serde_json::json!({
        "sessionId": "s", "update": {"sessionUpdate": "usage_update", "used": 12, "size": 100},
        "_meta": {"totalTokens": 999},
    })).unwrap());
    assert_eq!(grok_live_usage_step(&native, atlas, Some(1_000_000), None), None, "native ACP usage wins");
}

#[tokio::test]
async fn atlas_context_reads_handshake_and_tracks_model_switches() {
    let atlas = AgentType::Custom("atlas");
    let mut st = SessionState::new("c".into(), atlas, None, "w".into(), None);
    let meta = serde_json::from_value(serde_json::json!({"x.ai/sessionConfig": {"options": [
        {"id": "model-a", "category": "model", "label": "A", "selected": true}
    ]}})).unwrap();
    let models = serde_json::json!({"currentModelId": "model-b", "availableModels": [
        {"modelId": "model-a", "_meta": {"totalContextTokens": 1_000_000}},
        {"modelId": "model-b", "_meta": {"totalContextTokens": 272_000}}
    ]});
    let specs = parse_grok_model_specs(Some(&models));
    remember_context(&mut st, Some(&meta), Some(&models));
    assert_eq!(st.atlas_context_model.as_deref(), Some("model-b"), "explicit current model wins");
    let state = Arc::new(RwLock::new(st));
    assert_eq!(current_context_window(&state).await, Some(272_000));
    let switched = synthesize_grok_config_options(Some(&meta), &specs, None).unwrap();
    state.write().await.config_options = Some(switched);
    assert_eq!(current_context_window(&state).await, Some(1_000_000));
    let mut st = state.write().await;
    remember_context(&mut st, Some(&meta), None);
    assert_eq!(st.atlas_context_model.as_deref(), Some("model-a"), "metadata fallback");
    remember_context(&mut st, None, None);
    assert!(st.atlas_context_model.is_none(), "fork must discard the parent's fallback");
    assert!(st.grok_model_specs.is_none());
}

#[test]
fn atlas_context_catalog_uses_its_own_home() {
    let root = tempfile::tempdir().unwrap();
    let home = context_metadata_home(Some(root.path().to_path_buf()));
    assert_eq!(home, root.path().join(".atlas"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(root.path().join(".grok")).unwrap();
    std::fs::write(root.path().join(".grok/models_cache.json"), r#"{"models":{"atlas-model":{"info":{"context_window":42}}}}"#).unwrap();
    assert_eq!(grok_offline_context_window("atlas-model", &home), None);
    std::fs::write(home.join("config.toml"), "[model.atlas-model]\ncontext_window = 1000000\n").unwrap();
    assert_eq!(grok_offline_context_window("atlas-model", &home), Some(1_000_000));
    std::fs::write(home.join("models_cache.json"), r#"{"models":{"atlas-model":{"info":{"context_window":272000}}}}"#).unwrap();
    assert_eq!(grok_offline_context_window("atlas-model", &home), Some(272_000));
}

#[tokio::test]
async fn atlas_context_usage_survives_transcript_reopen() {
    use crate::acp_transcript::{record_entry_in, record_header_in, EntryKind, TranscriptHeader};
    use crate::parsers::{acp_native::AcpNativeParser, AgentParser};
    let root = tempfile::tempdir().unwrap();
    let atlas = AgentType::Custom("atlas");
    record_header_in(root.path(), "atlas", &TranscriptHeader::new("custom:atlas", "s", "/repo", 1)).await.unwrap();
    record_entry_in(root.path(), "atlas", "s", EntryKind::Prompt, serde_json::json!([{"type":"text","text":"hi"}])).await.unwrap();
    record_entry_in(root.path(), "atlas", "s", EntryKind::Update, serde_json::json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}})).await.unwrap();
    // This fixture tests context-only stats. An explicit zero duration
    // keeps its absence of timing stats independent of writer scheduling.
    record_entry_in(
        root.path(),
        "atlas",
        "s",
        EntryKind::TurnEnd,
        serde_json::json!({"stopReason": "end_turn", "durationMs": 0}),
    )
    .await
    .unwrap();
    let frame = atlas_usage_frame("session/update", "s", serde_json::json!(3740));
    let (used, size) = grok_live_usage_step(&frame, atlas, Some(1_000_000), None).unwrap();
    queue_context_usage_in(root.path(), "s", (used, size)).await.unwrap();
    let other = crate::acp::dialect::dialect_for(AgentType::Custom("other"));
    let Dispatch::Notification(message) = &frame else { panic!("a notification"); };
    assert!(other.live_usage(&RawFrame { method: message.method(), params: message.params() }, &mut DialectState::default()).is_none());
    let parser = AcpNativeParser::new_in(atlas, root.path().to_path_buf());
    let detail = parser.get_conversation("s").unwrap();
    let stats = detail.session_stats.unwrap();
    assert_eq!(stats.context_window_used_tokens, Some(3740));
    assert_eq!(stats.context_window_max_tokens, Some(1_000_000));
    assert!((stats.context_window_usage_percent.unwrap() - 0.374).abs() < 1e-9);
    assert!(detail.turns.iter().all(|turn| turn.usage.is_none()), "occupancy is not billable usage");
    queue_context_usage_in(root.path(), "s", (3740, 0)).await.unwrap();
    let unknown = parser.get_conversation("s").unwrap();
    // With no billable usage or duration in this transcript, an unknown
    // context window leaves no stats at all. It must not retain the old ring.
    assert!(unknown.session_stats.is_none(), "unknown window clears the old denominator");
    assert_eq!(unknown.turns.len(), detail.turns.len(), "clearing stats preserves the conversation");
    queue_context_usage_in(root.path(), "s", (3740, 272_000)).await.unwrap();
    let restored = parser.get_conversation("s").unwrap().session_stats.unwrap();
    assert_eq!(restored.context_window_used_tokens, Some(3740));
    assert_eq!(restored.context_window_max_tokens, Some(272_000));
    assert!((restored.context_window_usage_percent.unwrap() - (3740.0 / 272_000.0 * 100.0)).abs() < 1e-9);
}

#[test]
fn atlas_context_rejects_a_different_sessions_metadata() {
    let cb = CodeBuddyLiveState {
        grok_turn_context_window: Some(1_000_000),
        ..CodeBuddyLiveState::default()
    };
    let frame = atlas_usage_frame("session/update", "another-session", serde_json::json!(3740));
    assert_eq!(context_metadata_usage_step(&frame, AgentType::Custom("atlas"), "s", &cb), None);
    assert_eq!(context_metadata_usage_step(&frame, AgentType::Custom("atlas"), "another-session", &cb), Some((3740, 1_000_000)));
}
