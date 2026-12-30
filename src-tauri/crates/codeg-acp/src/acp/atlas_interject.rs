//! Atlas native interjection wire adapter and turn-completion hold.
//!
//! The connection loop owns I/O and lifecycle emission. This module decodes
//! Atlas notifications once and owns only the state needed to delay that
//! loop's original prompt response until its observed fallback work ends.
//! Fallback chunks stay in the same open Codeg turn; releasing the hold lets
//! the connection emit one Prompt-origin TurnComplete with the full result,
//! which also settles the parent's delegation through the normal lifecycle.

use std::collections::HashSet;
use std::time::Duration;

use agent_client_protocol::schema::v1::{PromptResponse, SessionId, StopReason};
use agent_client_protocol::{Agent, ConnectionTo, Dispatch, UntypedMessage};
use tokio::time::Instant;

use super::{
    map_prompt_blocks, version_at_least, SteerOutcome,
    raw_frame,
};
use crate::acp::dialect::grok::GROK_EXT_UPDATE_METHODS;

fn grok_frame_prompt_id(dispatch: &Dispatch) -> Option<&str> {
    raw_frame(dispatch).as_ref().and_then(crate::acp::dialect::grok::turns::grok_frame_prompt_id)
}

use crate::acp::error::AcpError;
use crate::acp::types::PromptInputBlock;
use crate::models::AgentType;

/// Send Atlas / Grok Build's native ACP interjection request (`_x.ai/interject`
/// on the wire, i.e. ACP `ExtRequest` method `x.ai/interject`) into the running
/// session's interjection buffer. Unlike `_session/steering`, Atlas drains it at
/// the next tool/model safe point without cancelling the current turn and keeps
/// the owning `session/prompt` in flight until the steered work completes
/// (measured live on Atlas 1.0.146).
pub(super) async fn send_atlas_interject_request(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    blocks: &[PromptInputBlock],
) -> Result<SteerOutcome, AcpError> {
    let params = build_atlas_interject_params(session_id.0.as_ref(), blocks);
    let untyped_req = UntypedMessage::new("_x.ai/interject", params).map_err(|e| {
        AcpError::protocol(format!("Failed to build Atlas interject request: {e}"))
    })?;
    let raw = cx
        .send_request_to(Agent, untyped_req)
        .block_task()
        .await
        .map_err(|e| AcpError::protocol(format!("Atlas interject request failed: {e}")))?;
    parse_atlas_interject_outcome(&raw)
}

/// Build the `_x.ai/interject` params. `InterjectRequest` takes `sessionId` and
/// `text`, with optional structured `content` blocks and `interjectionId`.
/// Both `text` and `content` are sent so legacy text-only and image-capable
/// parsing paths see the same message (`content` blocks use the exact encoding
/// of `session/prompt` via [`map_prompt_blocks`]).
fn build_atlas_interject_params(
    session_id: &str,
    blocks: &[PromptInputBlock],
) -> serde_json::Value {
    let text = blocks
        .iter()
        .filter_map(|block| match block {
            PromptInputBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::json!({
        "sessionId": session_id,
        "text": text,
        "content": map_prompt_blocks(blocks.to_vec()),
    })
}

/// Parse Atlas's `_x.ai/interject` acknowledgement. Grok's Rust ACP
/// `ExtResponse` wraps its payload under an inner `result`, so the wire
/// JSON-RPC `result` is `{"result":{"status":"queued"}}`; accept a bare
/// `{"status":"queued"}` as well in case that wrapper is removed. Only
/// `"queued"` proves the interjection was admitted; anything else is a protocol
/// error (and is never auto-resent, since consumption is unknown).
fn parse_atlas_interject_outcome(raw: &serde_json::Value) -> Result<SteerOutcome, AcpError> {
    let status = raw
        .get("result")
        .and_then(|inner| inner.get("status"))
        .or_else(|| raw.get("status"))
        .and_then(serde_json::Value::as_str);
    if status == Some("queued") {
        Ok(SteerOutcome::Injected)
    } else {
        Err(AcpError::protocol(format!(
            "unexpected Atlas interject response: {raw}"
        )))
    }
}

/// First Atlas version live-verified end-to-end for every assumption this
/// adapter makes: `_x.ai/interject` acks `{"result":{"status":"queued"}}`, a
/// missed-turn interject emits `_x.ai/queue/changed` `runningPromptId` carrying
/// the `interject-fallback-` prefix BEFORE the `_x.ai/session/info` FIFO barrier
/// responds, and `turn_completed` carries that `prompt_id` on
/// `_x.ai/session_notification`. Older releases are not claimed to match and
/// fail closed onto the pull channel.
const ATLAS_INTERJECT_MIN_VERSION: &str = "1.0.146";

/// Whether to negotiate `NativeSteering::AtlasInterject` on a custom agent.
///
/// Atlas does not implement `_session/steering` or advertise
/// `_meta.steering.supported`, so `synthesize_native_steering` never enables
/// `SessionSteering` for it. Its own ACP interjection extension (`_x.ai/interject`
/// on the wire) provides true non-cancelling mid-turn steering. Scoped to the
/// custom registry slug `atlas` plus Atlas's `grokShell` marker and a version
/// floor from `initialize._meta.agentVersion` so other custom agents and the
/// built-in Grok entry are unaffected.
pub(super) fn synthesize_atlas_interject(
    agent_type: AgentType,
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> bool {
    if !matches!(agent_type, AgentType::Custom("atlas")) {
        return false;
    }
    let Some(meta) = meta else {
        return false;
    };
    let grok_shell = meta
        .get("grokShell")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let version_ok = meta
        .get("agentVersion")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|v| version_at_least(v, ATLAS_INTERJECT_MIN_VERSION));
    grok_shell && version_ok
}

pub(super) const ATLAS_FALLBACK_PROMPT_PREFIX: &str = "interject-fallback-";
const ATLAS_HOLD_QUIET_MS: u64 = 500;
const ATLAS_BARRIER_TIMEOUT: Duration = Duration::from_secs(5);

/// A failed or timed-out barrier retains the existing quiet-window policy:
/// finish observed fallbacks and wait for quiet, then consume the prompt reply.
/// The caller logs unconfirmed barriers; they are not evidence of FIFO ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BarrierOutcome {
    Confirmed,
    TimedOut,
    Failed,
}

pub(super) type AtlasHoldBarrierFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = BarrierOutcome> + Send>>;

/// Atlas 1.0.146 handles session/info on the same session actor as interject.
/// A confirmed response follows stranded-interjection flushing and any resulting
/// queue/changed notification on the ordered ACP stream.
pub(super) async fn atlas_session_actor_barrier(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
) -> BarrierOutcome {
    let params = serde_json::json!({ "sessionId": session_id.0.as_ref() });
    let Ok(req) = UntypedMessage::new("_x.ai/session/info", params) else {
        return BarrierOutcome::Failed;
    };
    match tokio::time::timeout(
        ATLAS_BARRIER_TIMEOUT,
        cx.send_request_to(Agent, req).block_task(),
    )
    .await
    {
        Ok(Ok(_)) => BarrierOutcome::Confirmed,
        Ok(Err(_)) => BarrierOutcome::Failed,
        Err(_) => BarrierOutcome::TimedOut,
    }
}

/// Both Atlas completion methods have identical state-machine meaning.
#[derive(Debug, Clone, Copy)]
enum SteerEvent<'a> {
    PromptCompleted {
        prompt_id: &'a str,
        reason: &'a str,
    },
    FallbackActivity {
        prompt_id: &'a str,
    },
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Observation<'a> {
    original_prompt_hint: Option<&'a str>,
    event: Option<SteerEvent<'a>>,
}

impl<'a> Observation<'a> {
    pub(super) fn completed_fallback_id(&self) -> Option<&'a str> {
        match self.event {
            Some(SteerEvent::PromptCompleted { prompt_id, .. }) if is_fallback(prompt_id) => {
                Some(prompt_id)
            }
            _ => None,
        }
    }
}

fn is_fallback(prompt_id: &str) -> bool {
    prompt_id.starts_with(ATLAS_FALLBACK_PROMPT_PREFIX)
}

fn completion(message: &UntypedMessage) -> Option<SteerEvent<'_>> {
    let (payload, id_key, reason_key) = if message.method() == "_x.ai/session/prompt_complete" {
        (&message.params, "promptId", "stopReason")
    } else if GROK_EXT_UPDATE_METHODS.contains(&message.method()) {
        let update = message.params.get("update")?;
        if update.get("sessionUpdate").and_then(|v| v.as_str())? != "turn_completed" {
            return None;
        }
        (update, "prompt_id", "stop_reason")
    } else {
        return None;
    };
    Some(SteerEvent::PromptCompleted {
        prompt_id: payload.get(id_key)?.as_str()?,
        reason: payload
            .get(reason_key)
            .and_then(|v| v.as_str())
            .unwrap_or("end_turn"),
    })
}

fn fallback_activity<'a>(
    dispatch: &'a Dispatch,
    message: &'a UntypedMessage,
) -> Option<SteerEvent<'a>> {
    let prompt_id = match message.method() {
        "_x.ai/queue/changed" => {
            let running = message.params.get("runningPromptId").and_then(|v| v.as_str());
            running.filter(|id| is_fallback(id)).or_else(|| {
                message
                    .params
                    .get("entries")?
                    .as_array()?
                    .iter()
                    .filter_map(|entry| entry.get("id").and_then(|v| v.as_str()))
                    .find(|id| is_fallback(id))
            })
        }
        "session/update" => grok_frame_prompt_id(dispatch).filter(|id| is_fallback(id)),
        _ => None,
    }?;
    Some(SteerEvent::FallbackActivity { prompt_id })
}

/// Parse once: both the hold and the connection's ended-id journal use this view.
pub(super) fn parse_dispatch(dispatch: &Dispatch) -> Observation<'_> {
    let Dispatch::Notification(message) = dispatch else {
        return Observation::default();
    };
    let candidates = [
        grok_frame_prompt_id(dispatch),
        message.params.get("promptId").and_then(|v| v.as_str()),
        message.params.get("prompt_id").and_then(|v| v.as_str()),
        message.params.get("runningPromptId").and_then(|v| v.as_str()),
    ];
    Observation {
        original_prompt_hint: candidates
            .into_iter()
            .flatten()
            .find(|id| !is_fallback(id)),
        event: completion(message).or_else(|| fallback_activity(dispatch, message)),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
enum SteerPhase {
    #[default]
    NotAdmitted,
    Admitted,
    Released,
}

/// Delays the original prompt response without emitting a second Codeg turn.
///
/// Invariants:
/// - Ending a fallback removes it from active and prevents reactivation.
/// - Current-turn ownership survives completion so the other completion method
///   can still contribute a failure; seeded earlier-turn ids never gain ownership.
/// - The gate holds only after a steer is admitted and original end is observed.
/// - Release needs a finished barrier attempt, no active fallbacks and quiet.
/// - Release is terminal for this prompt response; only the connection emits
///   TurnComplete and settles the parent's delegation.
#[derive(Debug, Default)]
pub(super) struct AtlasSteerTurnHold {
    phase: SteerPhase,
    original_prompt_id: Option<String>,
    prompt_end_seen: bool,
    barrier: Option<BarrierOutcome>,
    active_fallbacks: HashSet<String>,
    ended_fallbacks: HashSet<String>,
    current_fallbacks: HashSet<String>,
    quiet_deadline: Option<Instant>,
    fallback_terminal_stop: Option<StopReason>,
}

impl AtlasSteerTurnHold {
    /// Seed from connection-lifetime ended ids to ignore previous turns' frames.
    pub(super) fn new_with_ended(ended: &HashSet<String>) -> Self {
        Self {
            ended_fallbacks: ended.clone(),
            ..Default::default()
        }
    }

    pub(super) fn note_steer_admitted(&mut self) {
        if self.phase != SteerPhase::Released {
            self.phase = SteerPhase::Admitted;
        }
        self.barrier = None;
        self.quiet_deadline = None;
    }

    pub(super) fn is_holding(&self) -> bool {
        self.phase == SteerPhase::Admitted && self.prompt_end_seen
    }

    pub(super) fn needs_barrier(&self) -> bool {
        self.is_holding() && self.barrier.is_none()
    }

    pub(super) fn timer_deadline(&self) -> Option<Instant> {
        if self.is_holding() {
            self.quiet_deadline
        } else {
            None
        }
    }

    fn waiting_only_for_quiet(&self) -> bool {
        self.is_holding() && self.barrier.is_some() && self.active_fallbacks.is_empty()
    }

    fn update_quiet(&mut self, now: Instant) {
        if self.waiting_only_for_quiet() {
            self.quiet_deadline
                .get_or_insert(now + Duration::from_millis(ATLAS_HOLD_QUIET_MS));
        } else {
            self.quiet_deadline = None;
        }
    }

    pub(super) fn note_barrier_done(&mut self, outcome: BarrierOutcome, now: Instant) {
        self.barrier = Some(outcome);
        self.update_quiet(now);
    }

    fn note_fallback_completed(&mut self, prompt_id: &str, reason: &str) {
        self.active_fallbacks.remove(prompt_id);
        self.ended_fallbacks.insert(prompt_id.to_string());
        if self.current_fallbacks.contains(prompt_id)
            && reason != "end_turn"
            && self.fallback_terminal_stop.is_none()
        {
            self.fallback_terminal_stop = Some(fallback_stop_reason(reason));
        }
    }

    /// Observe before the prompt reply, even if no steer has yet been admitted.
    pub(super) fn observe(&mut self, frame: &Observation<'_>, now: Instant) {
        if self.original_prompt_id.is_none() {
            self.original_prompt_id = frame.original_prompt_hint.map(str::to_owned);
        }
        match frame.event {
            Some(SteerEvent::PromptCompleted { prompt_id, reason }) if is_fallback(prompt_id) => {
                self.note_fallback_completed(prompt_id, reason);
            }
            Some(SteerEvent::PromptCompleted { prompt_id, reason })
                if self.original_prompt_id.as_deref() == Some(prompt_id) && reason == "end_turn" =>
            {
                self.prompt_end_seen = true;
            }
            Some(SteerEvent::FallbackActivity { prompt_id })
                if !self.ended_fallbacks.contains(prompt_id) =>
            {
                self.active_fallbacks.insert(prompt_id.to_string());
                self.current_fallbacks.insert(prompt_id.to_string());
            }
            _ => {}
        }
        self.update_quiet(now);
    }

    pub(super) fn release_if_due(&mut self, now: Instant) {
        if self.waiting_only_for_quiet() && self.quiet_deadline.is_some_and(|d| now >= d) {
            self.phase = SteerPhase::Released;
            self.quiet_deadline = None;
        }
    }

    /// Preserve original errors; only replace its success with an owned fallback failure.
    pub(super) fn override_prompt_result(
        &self,
        mut result: Result<PromptResponse, agent_client_protocol::Error>,
    ) -> Result<PromptResponse, agent_client_protocol::Error> {
        if self.phase != SteerPhase::NotAdmitted {
            if let (Some(stop), Ok(response)) = (self.fallback_terminal_stop, &mut result) {
                if response.stop_reason == StopReason::EndTurn {
                    response.stop_reason = stop;
                }
            }
        }
        result
    }
}

fn fallback_stop_reason(raw: &str) -> StopReason {
    match raw {
        "cancelled" => StopReason::Cancelled,
        "max_tokens" => StopReason::MaxTokens,
        "max_turn_requests" => StopReason::MaxTurnRequests,
        // Keep the adapter's existing failure mapping for refusal/error/unknown.
        _ => StopReason::Refusal,
    }
}

#[cfg(test)]
#[path = "atlas_interject_tests.rs"]
mod tests;
