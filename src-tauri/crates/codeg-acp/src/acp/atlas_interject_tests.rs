//! Protocol decoding and hold-state regressions; no connection-loop or database fixture.

use super::super::{remember_grok_ended_prompt, synthesize_native_steering};
use super::*;

type GrokFrame = (&'static str, serde_json::Value);

fn meta_map(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    value.as_object().expect("metadata object").clone()
}

fn fallback_activity_id(dispatch: &Dispatch) -> Option<&str> {
    match parse_dispatch(dispatch).event {
        Some(SteerEvent::FallbackActivity { prompt_id }) => Some(prompt_id),
        _ => None,
    }
}

fn completed_fallback_id(dispatch: &Dispatch) -> Option<&str> {
    parse_dispatch(dispatch).completed_fallback_id()
}

impl AtlasSteerTurnHold {
    fn observe_dispatch(&mut self, dispatch: &Dispatch, now: Instant) {
        self.observe(&parse_dispatch(dispatch), now);
    }
}

fn grok_frame(
    method: &'static str,
    update: serde_json::Value,
    meta: serde_json::Value,
) -> GrokFrame {
    (
        method,
        serde_json::json!({"sessionId": "s1", "update": update, "_meta": meta}),
    )
}

fn grok_chunk(kind: &str, text: &str, prompt_id: Option<&str>) -> GrokFrame {
    let mut meta = serde_json::json!({"eventId": "s1-chunk", "totalTokens": 2597});
    if let Some(prompt_id) = prompt_id {
        meta["promptId"] = prompt_id.into();
    }
    grok_frame(
        "session/update",
        serde_json::json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}),
        meta,
    )
}

fn grok_turn_completed_frame(prompt_id: &str, stop_reason: &str) -> GrokFrame {
    grok_frame(
        "_x.ai/session_notification",
        serde_json::json!({
            "sessionUpdate": "turn_completed",
            "prompt_id": prompt_id,
            "stop_reason": stop_reason,
            "elapsed_ms": 5798,
        }),
        serde_json::json!({"eventId": "s1-done"}),
    )
}

#[test]
fn synthesize_atlas_interject_gates_on_custom_atlas_marker_and_version() {
    let valid = meta_map(serde_json::json!({
        "grokShell": true,
        "agentVersion": "1.0.146"
    }));
    assert!(synthesize_atlas_interject(
        AgentType::Custom("atlas"),
        Some(&valid)
    ));
    // Standard `_session/steering` policy must still stay off for Atlas.
    assert!(!synthesize_native_steering(
        AgentType::Custom("atlas"),
        Some(&valid),
        None
    ));
    assert!(!synthesize_native_steering(
        AgentType::Custom("atlas"),
        Some(&valid),
        Some(&agent_client_protocol::schema::v1::Implementation::new(
            "atlas", "1.0.146"
        ))
    ));

    // Only the live-verified floor and above pass; prereleases of the floor fail.
    for (version, expected) in [
        ("1.0.146", true),
        ("1.0.150", true),
        ("2.0.0", true),
        ("1.0.145", false),
        ("1.0.0", false),
        ("1.0.146-rc.1", false),
    ] {
        let meta = meta_map(serde_json::json!({
            "grokShell": true,
            "agentVersion": version
        }));
        assert_eq!(
            synthesize_atlas_interject(AgentType::Custom("atlas"), Some(&meta)),
            expected,
            "version {version}"
        );
    }

    // Wrong agent slug, missing/non-bool marker, missing meta/version all fail closed.
    assert!(!synthesize_atlas_interject(
        AgentType::Custom("other"),
        Some(&valid)
    ));
    assert!(!synthesize_atlas_interject(AgentType::Grok, Some(&valid)));
    assert!(!synthesize_atlas_interject(AgentType::Custom("atlas"), None));
    let no_marker = meta_map(serde_json::json!({"agentVersion": "1.0.146"}));
    assert!(!synthesize_atlas_interject(
        AgentType::Custom("atlas"),
        Some(&no_marker)
    ));
    let string_marker = meta_map(serde_json::json!({
        "grokShell": "true",
        "agentVersion": "1.0.146"
    }));
    assert!(!synthesize_atlas_interject(
        AgentType::Custom("atlas"),
        Some(&string_marker)
    ));
    let no_version = meta_map(serde_json::json!({"grokShell": true}));
    assert!(!synthesize_atlas_interject(
        AgentType::Custom("atlas"),
        Some(&no_version)
    ));
}

#[test]
fn build_atlas_interject_params_carries_text_and_prompt_blocks() {
    let text_only = build_atlas_interject_params(
        "sess-atlas",
        &[crate::acp::types::PromptInputBlock::Text {
            text: "steer left".into(),
        }],
    );
    assert_eq!(text_only["sessionId"], "sess-atlas");
    assert_eq!(text_only["text"], "steer left");
    assert_eq!(
        text_only["content"],
        serde_json::json!([{ "type": "text", "text": "steer left" }])
    );

    let with_image = build_atlas_interject_params(
        "sess-atlas",
        &[
            crate::acp::types::PromptInputBlock::Text {
                text: "look at".into(),
            },
            crate::acp::types::PromptInputBlock::Text {
                text: "this".into(),
            },
            crate::acp::types::PromptInputBlock::Image {
                data: "aGk=".into(),
                mime_type: "image/png".into(),
                uri: None,
            },
        ],
    );
    assert_eq!(with_image["text"], "look at\nthis");
    assert_eq!(with_image["content"][0]["text"], "look at");
    assert_eq!(with_image["content"][2]["type"], "image");
    assert_eq!(with_image["content"][2]["mimeType"], "image/png");
}

#[test]
fn parse_atlas_interject_outcome_accepts_only_queued_status() {
    assert_eq!(
        parse_atlas_interject_outcome(
            &serde_json::json!({"result": {"status": "queued"}})
        )
        .unwrap(),
        SteerOutcome::Injected
    );
    assert_eq!(
        parse_atlas_interject_outcome(&serde_json::json!({"status": "queued"})).unwrap(),
        SteerOutcome::Injected
    );
    assert!(
        parse_atlas_interject_outcome(&serde_json::json!({
            "result": {"status": "interjected"}
        }))
        .is_err()
    );
    assert!(parse_atlas_interject_outcome(&serde_json::json!({})).is_err());
    assert!(parse_atlas_interject_outcome(&serde_json::Value::Null).is_err());
}

#[test]
fn atlas_fallback_frame_prompt_id_reads_only_fallback_ids() {
    let queue_running = |id: &str| {
        Dispatch::Notification(
            UntypedMessage::new(
                "_x.ai/queue/changed",
                serde_json::json!({
                    "sessionId": "s1", "entries": [], "runningPromptId": id
                }),
            )
            .unwrap(),
        )
    };
    let fallback_id = "interject-fallback-01a2-test";
    assert_eq!(
        fallback_activity_id(&queue_running(fallback_id)),
        Some(fallback_id)
    );
    assert_eq!(
        fallback_activity_id(&queue_running("normal-prompt-id")),
        None
    );
    assert_eq!(
        fallback_activity_id(&Dispatch::Notification(
            UntypedMessage::new(
                "_x.ai/queue/changed",
                serde_json::json!({"sessionId": "s1", "entries": []}),
            )
            .unwrap(),
        )),
        None
    );
    let chunk = grok_chunk("agent_message_chunk", "work", Some(fallback_id));
    let chunk_dispatch = Dispatch::Notification(UntypedMessage::new(chunk.0, chunk.1).unwrap());
    assert_eq!(
        fallback_activity_id(&chunk_dispatch),
        Some(fallback_id)
    );
    let done = grok_turn_completed_frame(fallback_id, "end_turn");
    let done_dispatch = Dispatch::Notification(UntypedMessage::new(done.0, done.1).unwrap());
    assert_eq!(completed_fallback_id(&done_dispatch), Some(fallback_id));
    assert_eq!(
        fallback_activity_id(&done_dispatch),
        None,
        "turn_completed must be handled as completion, not new activity"
    );
}

fn atlas_test_prompt_complete_dispatch(prompt_id: &str) -> Dispatch {
    atlas_test_prompt_complete_dispatch_with_reason(prompt_id, "end_turn")
}

fn atlas_test_prompt_complete_dispatch_with_reason(prompt_id: &str, reason: &str) -> Dispatch {
    Dispatch::Notification(
        UntypedMessage::new(
            "_x.ai/session/prompt_complete",
            serde_json::json!({
                "sessionId": "s1",
                "promptId": prompt_id,
                "stopReason": reason,
            }),
        )
        .unwrap(),
    )
}

fn atlas_test_queue_running_dispatch(prompt_id: &str) -> Dispatch {
    Dispatch::Notification(
        UntypedMessage::new(
            "_x.ai/queue/changed",
            serde_json::json!({
                "sessionId": "s1",
                "entries": [],
                "runningPromptId": prompt_id,
            }),
        )
        .unwrap(),
    )
}

fn atlas_test_turn_completed_dispatch(prompt_id: &str, reason: &str) -> Dispatch {
    let frame = grok_turn_completed_frame(prompt_id, reason);
    Dispatch::Notification(UntypedMessage::new(frame.0, frame.1).unwrap())
}

#[test]
fn atlas_hold_records_prompt_end_even_before_steer_is_admitted() {
    let t0 = tokio::time::Instant::now();
    let mut hold = AtlasSteerTurnHold::default();
    // P1 #1 order: prompt_complete is processed BEFORE any steer is admitted.
    hold.observe_dispatch(&atlas_test_prompt_complete_dispatch("p-main"), t0);
    assert!(!hold.is_holding(), "no steer yet -> no hold yet");
    assert!(!hold.needs_barrier());
    // Fallback queued/streaming right after, still before Steer loop command.
    hold.observe_dispatch(
        &atlas_test_queue_running_dispatch("interject-fallback-before-steer"),
        t0,
    );
    hold.note_steer_admitted();
    assert!(
        hold.is_holding(),
        "admitting the steer must immediately close the gate on already-seen prompt end"
    );
    assert!(hold.needs_barrier(), "barrier starts at next loop top");
    // Even while active_fallbacks is non-empty, needs_barrier stays true
    // until note_barrier_done runs so loop top kicks the barrier once.
    hold.note_barrier_done(BarrierOutcome::Confirmed, t0 + std::time::Duration::from_millis(10));
    assert!(!hold.needs_barrier());
    assert_eq!(
        hold.timer_deadline(),
        None,
        "active fallback still blocks quiet timer"
    );
}

#[test]
fn atlas_hold_ignores_late_frames_of_ended_fallback_but_keeps_new_ones() {
    let t0 = tokio::time::Instant::now();
    let fb1 = "interject-fallback-done";
    let mut hold = AtlasSteerTurnHold::default();
    hold.note_steer_admitted();
    hold.observe_dispatch(&atlas_test_prompt_complete_dispatch("p-main"), t0);
    hold.observe_dispatch(&atlas_test_queue_running_dispatch(fb1), t0);
    hold.note_barrier_done(BarrierOutcome::Confirmed, t0 + std::time::Duration::from_millis(5));
    assert_eq!(hold.timer_deadline(), None, "fb1 active -> no quiet timer");

    // 1. fb1 turn_completed ends fb1 and arms quiet window.
    let t_done = t0 + std::time::Duration::from_millis(20);
    hold.observe_dispatch(&atlas_test_turn_completed_dispatch(fb1, "end_turn"), t_done);
    let expected_due = t_done + std::time::Duration::from_millis(ATLAS_HOLD_QUIET_MS);
    assert_eq!(hold.timer_deadline(), Some(expected_due));

    // 2. Late chunk AND stale queue/changed for the SAME fb1 id arrive in window.
    let t_late = t_done + std::time::Duration::from_millis(100);
    hold.observe_dispatch(&atlas_test_queue_running_dispatch(fb1), t_late);
    let late_chunk = grok_chunk("agent_message_chunk", "late tail", Some(fb1));
    let late_dispatch =
        Dispatch::Notification(UntypedMessage::new(late_chunk.0, late_chunk.1).unwrap());
    hold.observe_dispatch(&late_dispatch, t_late);

    // Must NOT be re-added and timer must remain the original deadline.
    assert_eq!(hold.timer_deadline(), Some(expected_due));
    assert!(hold.active_fallbacks.is_empty());
    hold.release_if_due(expected_due);
    assert!(!hold.is_holding(), "settles on original quiet deadline");

    // 3. A genuinely NEW fallback id arriving mid-window still re-holds properly.
    let mut hold2 = AtlasSteerTurnHold::default();
    let fb2 = "interject-fallback-next";
    hold2.note_steer_admitted();
    hold2.observe_dispatch(&atlas_test_prompt_complete_dispatch("p-main"), t0);
    hold2.observe_dispatch(&atlas_test_queue_running_dispatch(fb1), t0);
    hold2.note_barrier_done(BarrierOutcome::Confirmed, t0);
    hold2.observe_dispatch(&atlas_test_turn_completed_dispatch(fb1, "end_turn"), t_done);
    hold2.observe_dispatch(&atlas_test_queue_running_dispatch(fb2), t_late);
    assert!(hold2.is_holding());
    assert_eq!(
        hold2.timer_deadline(),
        None,
        "a brand-new fallback id is not filtered by ended_fallbacks"
    );
    hold2.observe_dispatch(&atlas_test_turn_completed_dispatch(fb2, "end_turn"), t_late);
    let due2 = hold2.timer_deadline().expect("new quiet window for fb2");
    hold2.release_if_due(due2);
    assert!(!hold2.is_holding());
}

#[test]
fn atlas_hold_previous_turn_ended_fallback_is_filtered_across_turns() {
    let t0 = tokio::time::Instant::now();
    let old_fb = "interject-fallback-prev-turn";
    let new_fb = "interject-fallback-current-turn";

    // Connection-lifetime set that remembers ended prompt ids across prompts.
    let mut conn_ended = std::collections::HashSet::new();
    let turn1_done = atlas_test_turn_completed_dispatch(old_fb, "end_turn");
    if let Some(id) = completed_fallback_id(&turn1_done) {
        remember_grok_ended_prompt(&mut conn_ended, id);
    }
    assert!(conn_ended.contains(old_fb));

    // Turn 2 hold is seeded from the connection-level ended set.
    let mut hold = AtlasSteerTurnHold::new_with_ended(&conn_ended);
    // Old turn's late chunk and stale queue notification arrive in turn 2.
    hold.observe_dispatch(&atlas_test_queue_running_dispatch(old_fb), t0);
    let late = grok_chunk("agent_message_chunk", "stale", Some(old_fb));
    hold.observe_dispatch(
        &Dispatch::Notification(UntypedMessage::new(late.0, late.1).unwrap()),
        t0,
    );
    assert!(
        hold.active_fallbacks.is_empty(),
        "previous turn's ended fallback must not enter this turn's active set"
    );

    // Turn 2 gets its own steer and prompt end, plus a stale FAILURE completion
    // for the old fallback — must not poison turn 2's terminal stop either.
    hold.note_steer_admitted();
    hold.observe_dispatch(&atlas_test_prompt_complete_dispatch("p-main"), t0);
    hold.observe_dispatch(
        &atlas_test_prompt_complete_dispatch_with_reason(old_fb, "cancelled"),
        t0,
    );
    hold.observe_dispatch(
        &atlas_test_turn_completed_dispatch(old_fb, "refusal"),
        t0 + std::time::Duration::from_millis(10),
    );
    assert_eq!(
        hold.fallback_terminal_stop, None,
        "stale failure completion of an old fallback must not poison new turn"
    );

    // New turn's own fallback still holds and releases normally.
    hold.observe_dispatch(&atlas_test_queue_running_dispatch(new_fb), t0);
    hold.note_barrier_done(BarrierOutcome::Confirmed, t0 + std::time::Duration::from_millis(20));
    assert_eq!(hold.timer_deadline(), None, "new fallback still holds turn 2");
    hold.observe_dispatch(
        &atlas_test_turn_completed_dispatch(new_fb, "end_turn"),
        t0 + std::time::Duration::from_millis(30),
    );
    let due = hold.timer_deadline().expect("quiet deadline after new fallback");
    hold.release_if_due(due);
    assert!(!hold.is_holding());
    let out = hold.override_prompt_result(Ok(
        agent_client_protocol::schema::v1::PromptResponse::new(StopReason::EndTurn),
    ));
    assert_eq!(out.unwrap().stop_reason, StopReason::EndTurn);
}

#[test]
fn atlas_hold_merges_fallback_completion_reasons_in_either_order() {
    let fallback = "interject-fallback-completion-order";
    for (raw, expected) in [
        ("refusal", StopReason::Refusal),
        ("max_tokens", StopReason::MaxTokens),
        ("max_turn_requests", StopReason::MaxTurnRequests),
        ("cancelled", StopReason::Cancelled),
        ("error", StopReason::Refusal),
    ] {
        for (prompt_stop, turn_stop) in [("end_turn", raw), (raw, "end_turn"), (raw, raw)] {
            for prompt_complete_first in [true, false] {
                let t0 = tokio::time::Instant::now();
                let mut hold = AtlasSteerTurnHold::default();
                hold.note_steer_admitted();
                hold.observe_dispatch(&atlas_test_prompt_complete_dispatch("p-main"), t0);
                hold.observe_dispatch(&atlas_test_queue_running_dispatch(fallback), t0);
                hold.note_barrier_done(BarrierOutcome::Confirmed, t0);
                let prompt_done =
                    atlas_test_prompt_complete_dispatch_with_reason(fallback, prompt_stop);
                let turn_done = atlas_test_turn_completed_dispatch(fallback, turn_stop);
                // Either completion form must survive into the next turn's
                // connection-level tombstones, including prompt_complete alone.
                assert_eq!(
                    completed_fallback_id(&prompt_done),
                    Some(fallback)
                );
                assert_eq!(
                    completed_fallback_id(&turn_done),
                    Some(fallback)
                );
                let completions = if prompt_complete_first {
                    [(&prompt_done, prompt_stop), (&turn_done, turn_stop)]
                } else {
                    [(&turn_done, turn_stop), (&prompt_done, prompt_stop)]
                };
                let mut saw_failure = false;
                for (completion, reason) in completions {
                    hold.observe_dispatch(completion, t0);
                    saw_failure |= reason != "end_turn";
                    assert_eq!(
                        hold.fallback_terminal_stop,
                        saw_failure.then_some(expected),
                        "each completion must preserve the failure seen so far"
                    );
                }
                // Duplicate success/late activity cannot erase the failure
                // or re-open the already completed fallback.
                hold.observe_dispatch(&atlas_test_prompt_complete_dispatch(fallback), t0);
                hold.observe_dispatch(&atlas_test_queue_running_dispatch(fallback), t0);
                assert!(hold.active_fallbacks.is_empty());
                let due = hold
                    .timer_deadline()
                    .expect("completed fallback releases hold");
                hold.release_if_due(due);
                assert!(!hold.is_holding());
                let response = hold
                    .override_prompt_result(Ok(
                        agent_client_protocol::schema::v1::PromptResponse::new(
                            StopReason::EndTurn,
                        ),
                    ))
                    .unwrap();
                assert_eq!(
                    response.stop_reason, expected,
                    "prompt={prompt_stop}, turn={turn_stop}, prompt_first={prompt_complete_first}"
                );
            }
        }
    }
}

#[test]
fn atlas_hold_fallback_non_end_turn_overrides_final_prompt_response_stop() {
    for (raw, expected) in [
        ("refusal", StopReason::Refusal),
        ("max_tokens", StopReason::MaxTokens),
        ("max_turn_requests", StopReason::MaxTurnRequests),
        ("cancelled", StopReason::Cancelled),
        ("error", StopReason::Refusal),
    ] {
        let t0 = tokio::time::Instant::now();
        let mut hold = AtlasSteerTurnHold::default();
        hold.note_steer_admitted();
        hold.observe_dispatch(&atlas_test_prompt_complete_dispatch("p-main"), t0);
        hold.observe_dispatch(
            &atlas_test_queue_running_dispatch("interject-fallback-f"),
            t0,
        );
        hold.observe_dispatch(
            &atlas_test_turn_completed_dispatch("interject-fallback-f", raw),
            t0 + std::time::Duration::from_millis(10),
        );
        assert!(hold.active_fallbacks.is_empty());
        let out = hold.override_prompt_result(Ok(
            agent_client_protocol::schema::v1::PromptResponse::new(StopReason::EndTurn),
        ));
        assert_eq!(
            out.unwrap().stop_reason,
            expected,
            "fallback {raw} must override original end_turn"
        );

        // An already non-end_turn original response is never overwritten.
        let original_cancelled = hold.override_prompt_result(Ok(
            agent_client_protocol::schema::v1::PromptResponse::new(StopReason::Cancelled),
        ));
        assert_eq!(original_cancelled.unwrap().stop_reason, StopReason::Cancelled);
    }

    // end_turn fallback does not override original end_turn.
    let t0 = tokio::time::Instant::now();
    let mut clean = AtlasSteerTurnHold::default();
    clean.note_steer_admitted();
    clean.observe_dispatch(&atlas_test_turn_completed_dispatch("interject-fallback-ok", "end_turn"), t0);
    let out = clean.override_prompt_result(Ok(
        agent_client_protocol::schema::v1::PromptResponse::new(StopReason::EndTurn),
    ));
    assert_eq!(out.unwrap().stop_reason, StopReason::EndTurn);
}

#[test]
fn atlas_barrier_outcomes_still_wait_for_observed_fallbacks_and_quiet() {
    for outcome in [
        BarrierOutcome::Confirmed,
        BarrierOutcome::TimedOut,
        BarrierOutcome::Failed,
    ] {
        let t0 = Instant::now();
        let mut hold = AtlasSteerTurnHold::default();
        hold.note_steer_admitted();
        hold.observe_dispatch(&atlas_test_prompt_complete_dispatch("p-main"), t0);
        hold.observe_dispatch(
            &atlas_test_queue_running_dispatch("interject-fallback-barrier"),
            t0,
        );
        hold.note_barrier_done(outcome, t0);
        assert!(!hold.needs_barrier());
        assert!(hold.is_holding());
        assert_eq!(
            hold.timer_deadline(),
            None,
            "active fallback must still finish"
        );
        hold.observe_dispatch(
            &atlas_test_turn_completed_dispatch("interject-fallback-barrier", "end_turn"),
            t0,
        );
        let due = hold
            .timer_deadline()
            .expect("finished attempt starts quiet window");
        hold.release_if_due(due - Duration::from_millis(1));
        assert!(hold.is_holding(), "barrier outcome never skips quiet");
        hold.release_if_due(due);
        assert!(!hold.is_holding());
    }
}

#[test]
fn atlas_observation_shares_completion_identity_with_the_ended_id_journal() {
    let original = atlas_test_prompt_complete_dispatch("p-main");
    assert_eq!(completed_fallback_id(&original), None);
    let chunk = grok_chunk(
        "agent_message_chunk",
        "text",
        Some("interject-fallback-pending"),
    );
    let chunk = Dispatch::Notification(UntypedMessage::new(chunk.0, chunk.1).unwrap());
    assert_eq!(completed_fallback_id(&chunk), None);
    assert!(matches!(
        parse_dispatch(&original).event,
        Some(SteerEvent::PromptCompleted {
            prompt_id: "p-main",
            reason: "end_turn"
        })
    ));
}
