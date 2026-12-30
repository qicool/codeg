// Included by connection::tests to share the real wire-loop fixtures and
// retain the existing integration-test paths used by targeted test filters.

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcRequest)]
#[request(method = "_x.ai/interject", response = serde_json::Value)]
#[serde(transparent)]
struct TestAtlasInterjectRequest(serde_json::Value);

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcRequest)]
#[request(method = "_x.ai/session/info", response = serde_json::Value)]
#[serde(transparent)]
struct TestSessionInfoRequest(serde_json::Value);

enum AtlasAgentCtrl {
    Raw(Vec<GrokFrame>),
    PromptEndNotifications,
    EndPrompt(Vec<GrokFrame>),
}

/// In-process loop harness speaking Atlas's captured 1.0.146 wire format.
/// `_x.ai/session/info` answers IMMEDIATELY and never sends prompt-end frames
/// or releases the prompt response — so tests drive turn end explicitly via
/// `ctrl` with zero circular dependency on the production barrier request.
struct AtlasSteerLoop {
    state: Arc<RwLock<SessionState>>,
    cmd_tx: mpsc::Sender<ConnectionCommand>,
    events: tokio::sync::broadcast::Receiver<Arc<crate::acp::types::EventEnvelope>>,
    seen: Vec<AcpEvent>,
    ctrl: tokio::sync::mpsc::UnboundedSender<AtlasAgentCtrl>,
    respond: Arc<tokio::sync::Notify>,
    interjects: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    prompts: Arc<std::sync::atomic::AtomicUsize>,
    barriers: Arc<std::sync::atomic::AtomicUsize>,
    client: tokio::task::JoinHandle<()>,
    agent: tokio::task::JoinHandle<()>,
}

impl AtlasSteerLoop {
    async fn start(conn_id: &str, conversation_id: Option<i32>) -> Self {
        use agent_client_protocol::schema::v1::PromptResponse;
        let agent_type = AgentType::Custom("atlas");
        let prompts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let agent_prompts = Arc::clone(&prompts);
        let barriers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let agent_barriers = Arc::clone(&barriers);
        let interjects = Arc::new(std::sync::Mutex::new(Vec::new()));
        let agent_interjects = Arc::clone(&interjects);
        let respond = Arc::new(tokio::sync::Notify::new());
        let agent_respond = Arc::clone(&respond);
        let ctrl_prompt_respond = Arc::clone(&respond);
        let (ctrl, mut ctrl_rx) =
            tokio::sync::mpsc::unbounded_channel::<AtlasAgentCtrl>();
        let (client_end, agent_end) = agent_client_protocol::Channel::duplex();

        let agent = tokio::spawn(async move {
            let _ = Agent
                .builder()
                .on_receive_request(
                    async |_req: NewSessionRequest,
                           responder: Responder<NewSessionResponse>,
                           _cx: ConnectionTo<Client>| {
                        responder.respond(NewSessionResponse::new(SessionId::new("s1")))
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: PromptRequest,
                                responder: Responder<PromptResponse>,
                                cx: ConnectionTo<Client>| {
                        agent_prompts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let frames = vec![
                            grok_chunk(
                                "agent_message_chunk",
                                "MAIN_PARTIAL",
                                Some("p-main"),
                            ),
                            grok_barrier(),
                        ];
                        send_grok_frames(&cx, &frames)?;
                        let respond = Arc::clone(&agent_respond);
                        tokio::spawn(async move {
                            respond.notified().await;
                            let mut meta = serde_json::Map::new();
                            meta.insert("promptId".into(), serde_json::json!("p-main"));
                            responder.respond(
                                PromptResponse::new(StopReason::EndTurn).meta(meta),
                            )
                        });
                        Ok(())
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    async move |req: TestAtlasInterjectRequest,
                                responder: Responder<serde_json::Value>,
                                _cx: ConnectionTo<Client>| {
                        agent_interjects.lock().unwrap().push(req.0);
                        responder.respond(
                            serde_json::json!({"result": {"status": "queued"}}),
                        )
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    async move |_req: TestSessionInfoRequest,
                                responder: Responder<serde_json::Value>,
                                _cx: ConnectionTo<Client>| {
                        agent_barriers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        responder.respond(
                            serde_json::json!({"result": {"sessionId": "s1"}}),
                        )
                    },
                    on_receive_request!(),
                )
                .connect_with(agent_end, async move |cx: ConnectionTo<Client>| {
                    while let Some(item) = ctrl_rx.recv().await {
                        match item {
                            AtlasAgentCtrl::Raw(frames) => {
                                send_grok_frames(&cx, &frames)?;
                            }
                            AtlasAgentCtrl::PromptEndNotifications => {
                                let frames = vec![
                                    atlas_prompt_complete_frame("p-main"),
                                    grok_turn_completed_frame("p-main", "end_turn"),
                                ];
                                send_grok_frames(&cx, &frames)?;
                            }
                            AtlasAgentCtrl::EndPrompt(frames) => {
                                send_grok_frames(&cx, &frames)?;
                                ctrl_prompt_respond.notify_one();
                            }
                        }
                    }
                    std::future::pending::<Result<(), agent_client_protocol::Error>>().await
                })
                .await;
        });

        let mut initial_state = SessionState::new(
            conn_id.to_string(),
            agent_type,
            None,
            "win".to_string(),
            None,
        );
        initial_state.native_steering = Some(NativeSteering::AtlasInterject);
        initial_state.conversation_id = conversation_id;
        let state = Arc::new(RwLock::new(initial_state));
        let events = state.read().await.in_process_stream().subscribe();
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let shell = ConnectionShell::new(conn_id, cmd_rx);
        let loop_state = Arc::clone(&state);
        let loop_conn_id = conn_id.to_string();
        let perms = PendingPermissions::default();
        let loop_perms = perms.clone();
        let permission_state = Arc::clone(&state);
        let client = tokio::spawn(async move {
            let _ = Client
                .builder()
                .on_receive_request(
                    async move |req: RequestPermissionRequest,
                                responder: Responder<RequestPermissionResponse>,
                                cx: ConnectionTo<Agent>| {
                        handle_permission_request(
                            &cx,
                            &permission_state,
                            &EventEmitter::Noop,
                            &perms,
                            "/tmp",
                            agent_type,
                            req,
                            responder,
                        )
                        .await;
                        Ok(())
                    },
                    on_receive_request!(),
                )
                .connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
                    let raw = cx
                        .send_request_to(
                            Agent,
                            UntypedMessage::new("session/new", NewSessionRequest::new("/tmp"))?,
                        )
                        .block_task()
                        .await?;
                    let response: NewSessionResponse = serde_json::from_value(raw)
                        .map_err(agent_client_protocol::Error::into_internal_error)?;
                    let mut session = AgentSession::attach(&cx, response)?;
                    let perms = loop_perms;
                    let stderr_tail = Arc::new(StderrTail::new());
                    run_conversation_loop(
                        &mut session,
                        &loop_conn_id,
                        &EventEmitter::Noop,
                        &loop_state,
                        agent_type,
                        &perms,
                        &shell,
                        Arc::new(TerminalRuntime::with_base_env(BTreeMap::new())),
                        "/tmp",
                        false,
                        &[],
                        None,
                        &stderr_tail,
                    )
                    .await?;
                    Ok(())
                })
                .await;
        });

        Self {
            state,
            cmd_tx,
            events,
            seen: Vec::new(),
            ctrl,
            respond,
            interjects,
            prompts,
            barriers,
            client,
            agent,
        }
    }

    async fn open_turn(&mut self, prompt: &str) {
        self.state.write().await.turn_in_flight = true;
        self.cmd_tx
            .send(ConnectionCommand::Prompt {
                blocks: vec![PromptInputBlock::Text {
                    text: prompt.into(),
                }],
                user_message: None,
                internal_suffix: Vec::new(),
                reply_token: None,
                receipt: None,
                extension_frames: Vec::new(),
                origin: None,
            })
            .await
            .expect("the loop is running");
        self.until_text("MAIN_PARTIAL").await;
    }

    fn agent_sends(&self, frames: Vec<GrokFrame>) {
        self.ctrl
            .send(AtlasAgentCtrl::Raw(frames))
            .expect("the agent is running");
    }

    fn prompt_end_notifications(&self) {
        self.ctrl
            .send(AtlasAgentCtrl::PromptEndNotifications)
            .expect("the agent is running");
    }

    fn end_original_prompt(&self) {
        self.ctrl
            .send(AtlasAgentCtrl::EndPrompt(vec![
                atlas_prompt_complete_frame("p-main"),
                grok_turn_completed_frame("p-main", "end_turn"),
            ]))
            .expect("the agent is running");
    }

    fn release_prompt_response(&self) {
        self.respond.notify_one();
    }

    async fn steer(&self, text: &str) -> Result<SteerOutcome, AcpError> {
        let (reply, outcome) = oneshot::channel();
        let admitted = self.state.read().await.turns_completed;
        self.cmd_tx
            .send(ConnectionCommand::Steer {
                note_id: "atlas-test-steer".into(),
                admitted_turns_completed: admitted,
                recorded: oneshot::channel().1,
                blocks: vec![PromptInputBlock::Text { text: text.into() }],
                expect_turns_completed: None,
                extension_frames: Vec::new(),
                reply,
            })
            .await
            .expect("the loop is running");
        outcome.await.expect("the loop answers")
    }

    async fn until(&mut self, what: &str, matches: impl Fn(&AcpEvent) -> bool) -> usize {
        let deadline = std::time::Duration::from_secs(10);
        loop {
            let envelope = tokio::time::timeout(deadline, self.events.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!("timed out waiting for {what}; saw {:#?}", self.seen)
                })
                .expect("event stream");
            self.seen.push(envelope.payload.clone());
            if matches(&envelope.payload) {
                return self.seen.len() - 1;
            }
        }
    }

    async fn until_text(&mut self, text: &str) -> usize {
        self.until("the reply", |e| {
            matches!(e, AcpEvent::ContentDelta { text: delta, .. } if delta == text)
        })
        .await
    }

    async fn shutdown(self) {
        let _ = self.cmd_tx.send(ConnectionCommand::Disconnect).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.client).await;
        self.agent.abort();
    }
}

fn atlas_queue_changed_frame(prompt_id: &str) -> GrokFrame {
    (
        "_x.ai/queue/changed",
        serde_json::json!({
            "sessionId": "s1",
            "entries": [],
            "runningPromptId": prompt_id,
            "runningText": "steer",
            "runningKind": "prompt"
        }),
    )
}

fn atlas_prompt_complete_frame(prompt_id: &str) -> GrokFrame {
    (
        "_x.ai/session/prompt_complete",
        serde_json::json!({
            "sessionId": "s1",
            "promptId": prompt_id,
            "stopReason": "end_turn",
            "agentResult": null
        }),
    )
}

const ATLAS_TEST_FALLBACK_ID: &str = "interject-fallback-01a2xyz";

#[tokio::test]
async fn atlas_midturn_steer_without_fallback_completes_once() {
    let home = tempfile::tempdir().expect("tempdir");
    let home_str = home.path().to_string_lossy().into_owned();
    temp_env::async_with_vars([("CODEG_HOME", Some(home_str.as_str()))], async {
        let mut lp = AtlasSteerLoop::start("conn-atlas", None).await;
        lp.open_turn("do work").await;
        assert!(matches!(
            lp.steer("also do X").await,
            Ok(SteerOutcome::Injected)
        ));
        lp.end_original_prompt();
        lp.until("the turn end", |e| matches!(e, AcpEvent::TurnComplete { .. }))
            .await;
        assert_eq!(lp.state.read().await.turns_completed, 1);
        assert_eq!(lp.prompts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(lp.interjects.lock().unwrap().len(), 1);
        assert!(
            lp.barriers.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "barrier was queried even without fallback"
        );
        lp.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn atlas_fallback_head_then_prompt_end_then_tail_emits_one_complete_turn() {
    let home = tempfile::tempdir().expect("tempdir");
    let home_str = home.path().to_string_lossy().into_owned();
    temp_env::async_with_vars([("CODEG_HOME", Some(home_str.as_str()))], async {
        let mut lp = AtlasSteerLoop::start("conn-atlas", None).await;
        lp.open_turn("main task").await;
        assert!(matches!(
            lp.steer("steer mid turn").await,
            Ok(SteerOutcome::Injected)
        ));
        // Fallback head queued and streamed BEFORE original turn-end notices;
        // original prompt RPC response released AFTER prompt_complete/turn_completed.
        lp.agent_sends(vec![
            atlas_queue_changed_frame(ATLAS_TEST_FALLBACK_ID),
            grok_chunk("agent_message_chunk", "FB_PART1", Some(ATLAS_TEST_FALLBACK_ID)),
        ]);
        lp.end_original_prompt();

        lp.until_text("FB_PART1").await;
        assert!(lp.state.read().await.turn_in_flight);
        assert_eq!(lp.state.read().await.turns_completed, 0);

        lp.agent_sends(vec![
            grok_chunk("agent_message_chunk", "FB_PART2", Some(ATLAS_TEST_FALLBACK_ID)),
            grok_turn_completed_frame(ATLAS_TEST_FALLBACK_ID, "end_turn"),
        ]);
        let end_idx = lp
            .until("the single held turn end", |e| {
                matches!(e, AcpEvent::TurnComplete { .. })
            })
            .await;
        assert_eq!(turn_completes(&lp.seen).len(), 1, "{:#?}", lp.seen);
        assert_eq!(
            lp.seen.iter().filter_map(|event| match event {
                AcpEvent::TurnComplete { origin, .. } => Some(*origin),
                _ => None,
            }).collect::<Vec<_>>(),
            [TurnCompletionOrigin::Prompt]
        );
        let part2_at = lp
            .seen
            .iter()
            .position(|e| matches!(e, AcpEvent::ContentDelta { text, .. } if text == "FB_PART2"))
            .expect("fallback tail emitted");
        assert!(part2_at < end_idx);
        {
            let s = lp.state.read().await;
            assert_eq!(s.turns_completed, 1);
            assert!(!s.turn_in_flight);
            let text = s.last_assistant_text.as_deref().unwrap_or("");
            assert!(text.contains("FB_PART1") && text.contains("FB_PART2"), "{text:?}");
        }
        assert_eq!(lp.prompts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(lp.interjects.lock().unwrap().len(), 1);
        lp.shutdown().await;
    })
    .await;
}

/// turn_completed -> late chunk + stale queue/changed in quiet window ->
/// must still emit exactly ONE TurnComplete (never wedge on late events).
#[tokio::test]
async fn atlas_late_frames_after_fallback_completed_do_not_block_settlement() {
    let home = tempfile::tempdir().expect("tempdir");
    let home_str = home.path().to_string_lossy().into_owned();
    temp_env::async_with_vars([("CODEG_HOME", Some(home_str.as_str()))], async {
        let mut lp = AtlasSteerLoop::start("conn-atlas", None).await;
        lp.open_turn("main task").await;
        assert!(matches!(
            lp.steer("steer").await,
            Ok(SteerOutcome::Injected)
        ));
        lp.end_original_prompt();
        // Finish fallback with end_turn, immediately followed by late frames
        // of the SAME id (arrive well inside the 500ms quiet window).
        lp.agent_sends(vec![
            atlas_queue_changed_frame(ATLAS_TEST_FALLBACK_ID),
            grok_turn_completed_frame(ATLAS_TEST_FALLBACK_ID, "end_turn"),
            atlas_queue_changed_frame(ATLAS_TEST_FALLBACK_ID),
            grok_chunk(
                "agent_message_chunk",
                "LATE_STRAGGLER",
                Some(ATLAS_TEST_FALLBACK_ID),
            ),
        ]);

        // Would time out on the re-add bug because no second completion arrives.
        lp.until("held turn completion despite late frames", |e| {
            matches!(e, AcpEvent::TurnComplete { .. })
        })
        .await;
        assert_eq!(lp.state.read().await.turns_completed, 1);
        assert_eq!(turn_completes(&lp.seen).len(), 1);
        assert!(!lp.state.read().await.turn_in_flight);
        lp.shutdown().await;
    })
    .await;
}

/// Two consecutive prompts on the SAME connection loop: turn 1's fallback
/// ends and turn 1 settles; in turn 2 stale queue/changed + late chunk of
/// turn 1's fallback arrive BEFORE turn 2's own steer; turn 2 then ends with
/// NO new fallback turn -> must still complete once without waiting forever.
#[tokio::test]
async fn atlas_second_turn_ignores_previous_turn_fallback_stragglers() {
    let home = tempfile::tempdir().expect("tempdir");
    let home_str = home.path().to_string_lossy().into_owned();
    temp_env::async_with_vars([("CODEG_HOME", Some(home_str.as_str()))], async {
        let mut lp = AtlasSteerLoop::start("conn-atlas", None).await;
        // --- Turn 1 ---
        lp.open_turn("first task").await;
        assert!(matches!(
            lp.steer("first steer").await,
            Ok(SteerOutcome::Injected)
        ));
        lp.agent_sends(vec![
            atlas_queue_changed_frame(ATLAS_TEST_FALLBACK_ID),
            grok_chunk("agent_message_chunk", "T1_FB", Some(ATLAS_TEST_FALLBACK_ID)),
        ]);
        lp.end_original_prompt();
        lp.until_text("T1_FB").await;
        // prompt_complete alone must also persist the ended id for turn 2.
        lp.agent_sends(vec![atlas_prompt_complete_frame(ATLAS_TEST_FALLBACK_ID)]);
        lp.until("turn 1 completion", |e| {
            matches!(e, AcpEvent::TurnComplete { .. })
        })
        .await;
        assert_eq!(lp.state.read().await.turns_completed, 1);

        // --- Turn 2: previous turn's fallback stragglers arrive first ---
        lp.open_turn("second task").await;
        lp.agent_sends(vec![
            atlas_queue_changed_frame(ATLAS_TEST_FALLBACK_ID),
            grok_chunk(
                "agent_message_chunk",
                "OLD_FB_STRAGGLER",
                Some(ATLAS_TEST_FALLBACK_ID),
            ),
            grok_chunk(
                "agent_message_chunk",
                "T2_MARKER_AFTER_STALE",
                Some("p-main"),
            ),
        ]);
        // FIFO order proves inner loop already processed the stale frames.
        lp.until_text("T2_MARKER_AFTER_STALE").await;

        assert!(matches!(
            lp.steer("second turn steer").await,
            Ok(SteerOutcome::Injected)
        ));
        lp.end_original_prompt();

        // NO new fallback completion will ever come for the old fallback id.
        // On the cross-turn bug this `until` times out (10s) because the old
        // fallback id sits in turn 2's active_fallbacks forever.
        lp.until("turn 2 completion without phantom fallback wait", |e| {
            matches!(e, AcpEvent::TurnComplete { .. })
        })
        .await;
        assert_eq!(lp.state.read().await.turns_completed, 2);
        assert!(!lp.state.read().await.turn_in_flight);
        assert_eq!(lp.prompts.load(std::sync::atomic::Ordering::SeqCst), 2);
        lp.shutdown().await;
    })
    .await;
}

/// Reviewer P1 #1 loop sequence: original turn-end notifications are
/// processed by the loop BEFORE the Steer command is admitted; the interject
/// is still accepted (`queued`) and creates a fallback; the original prompt
/// RPC response only arrives after that. Hold MUST still engage and wait.
#[tokio::test]
async fn atlas_steer_after_prompt_end_processed_still_waits_for_fallback() {
    let home = tempfile::tempdir().expect("tempdir");
    let home_str = home.path().to_string_lossy().into_owned();
    temp_env::async_with_vars([("CODEG_HOME", Some(home_str.as_str()))], async {
        let mut lp = AtlasSteerLoop::start("conn-atlas", None).await;
        lp.open_turn("main task").await;

        // Step 1: turn-end notifications processed by loop BEFORE Steer exists.
        lp.prompt_end_notifications();
        lp.agent_sends(vec![grok_barrier()]);
        lp.until("end-notice barrier", |e| {
            matches!(e, AcpEvent::AvailableCommands { .. })
        })
        .await;
        assert_eq!(lp.state.read().await.turns_completed, 0);

        // Step 2: fallback queued before Steer loop command; Steer then accepted.
        lp.agent_sends(vec![
            atlas_queue_changed_frame(ATLAS_TEST_FALLBACK_ID),
            grok_chunk("agent_message_chunk", "FB_PART1", Some(ATLAS_TEST_FALLBACK_ID)),
        ]);
        assert!(matches!(
            lp.steer("steer admitted after end notice").await,
            Ok(SteerOutcome::Injected)
        ));
        lp.until_text("FB_PART1").await;

        // Step 3: original prompt RPC response finally arrives — must stay held.
        lp.release_prompt_response();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        {
            let s = lp.state.read().await;
            assert_eq!(
                s.turns_completed, 0,
                "parent/prompt must not settle before fallback finishes"
            );
            assert!(s.turn_in_flight);
        }

        // Step 4: fallback tail + turn_completed -> exactly one TurnComplete.
        lp.agent_sends(vec![
            grok_chunk("agent_message_chunk", "FB_PART2", Some(ATLAS_TEST_FALLBACK_ID)),
            grok_turn_completed_frame(ATLAS_TEST_FALLBACK_ID, "end_turn"),
        ]);
        lp.until("the single held turn end", |e| {
            matches!(e, AcpEvent::TurnComplete { .. })
        })
        .await;
        assert_eq!(lp.state.read().await.turns_completed, 1);
        let text = lp
            .state
            .read()
            .await
            .last_assistant_text
            .clone()
            .unwrap_or_default();
        assert!(text.contains("FB_PART1") && text.contains("FB_PART2"), "{text:?}");
        assert_eq!(lp.prompts.load(std::sync::atomic::Ordering::SeqCst), 1);
        lp.shutdown().await;
    })
    .await;
}

struct AtlasBrokerDepth;

#[async_trait::async_trait]
impl crate::acp::delegation::broker::ConversationDepthLookup for AtlasBrokerDepth {
    async fn parent_of(
        &self,
        _id: i32,
    ) -> Result<Option<i32>, crate::acp::delegation::types::DelegationError> {
        Ok(None)
    }
}

/// Full loop + ConnectionManager + lifecycle::handle_event + real broker
/// (`handle_request` driver) scenario shared by success and failure/cancel
/// fallback cases.
async fn run_atlas_delegation_case(
    fallback_stop: &str,
    expect_success: bool,
    expected_turn_stop: &str,
    prompt_complete_stop: Option<&str>,
) {
    use crate::acp::delegation::broker::{DelegationBroker, DelegationConfig};
    use crate::acp::delegation::spawner::{
        mock::MockSpawner, ConnectionSpawner, DelegationLink,
    };
    use crate::acp::delegation::types::{DelegationOutcome, DelegationRequest};
    use crate::acp::manager::ConnectionManager;
    use crate::db::service::conversation_service;
    use crate::db::test_helpers;
    use sea_orm::{ActiveModelTrait, Set};

    let home = tempfile::tempdir().expect("tempdir");
    let home_str = home.path().to_string_lossy().into_owned();
    temp_env::async_with_vars([("CODEG_HOME", Some(home_str.as_str()))], async {
        let db = test_helpers::fresh_in_memory_db().await;
        let folder_id = test_helpers::seed_folder(&db, "/tmp/atlas-steer-int").await;
        let child_conn = "conn-atlas";
        let parent = conversation_service::create(
            &db.conn,
            folder_id,
            AgentType::Custom("atlas"),
            None,
            None,
        )
        .await
        .unwrap();
        let child = conversation_service::create_with_delegation(
            &db.conn,
            folder_id,
            AgentType::Custom("atlas"),
            None,
            None,
            Some(DelegationLink {
                parent_conversation_id: parent.id,
                parent_tool_use_id: format!("tu-{child_conn}"),
                delegation_call_id: "pending".into(),
                assistant: None,
                agent_instance: None,
            }),
        )
        .await
        .unwrap();

        let mock = Arc::new(MockSpawner::new());
        mock.queue_spawn(Ok(child_conn.to_string())).await;
        mock.queue_send(Ok(child.id)).await;
        let broker = Arc::new(DelegationBroker::new(
            mock as Arc<dyn ConnectionSpawner>,
            Arc::new(AtlasBrokerDepth)
                as Arc<dyn crate::acp::delegation::broker::ConversationDepthLookup>,
        ));
        broker
            .set_config(DelegationConfig {
                enabled: true,
                ..DelegationConfig::default()
            })
            .await;
        let request = DelegationRequest {
            parent_connection_id: format!("parent-of-{child_conn}"),
            parent_conversation_id: parent.id,
            parent_tool_use_id: format!("tu-{child_conn}"),
            agent_type: AgentType::ClaudeCode,
            agent_instance: None,
            task: "do x".into(),
            working_dir: None,
            requested_working_dir: None,
            external_handle: None,
            assistant: None,
            asked: None,
        };
        let driver = {
            let broker = broker.clone();
            tokio::spawn(async move { broker.handle_request(request).await })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while broker.pending_count().await == 0 {
            if std::time::Instant::now() >= deadline {
                panic!("broker never registered pending entry");
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let call_id = broker.peek_first_pending_call_id().await.unwrap();
        crate::db::entities::conversation::ActiveModel {
            id: Set(child.id),
            delegation_call_id: Set(Some(call_id)),
            ..Default::default()
        }
        .update(&db.conn)
        .await
        .unwrap();

        let mut lp = AtlasSteerLoop::start(child_conn, Some(child.id)).await;
        let mgr = ConnectionManager::new();
        mgr.connections.lock().await.insert(
            child_conn.to_string(),
            AgentConnection {
                id: child_conn.to_string(),
                agent_type: AgentType::Custom("atlas"),
                instance: codeg_protocol::agent::AgentInstanceId::default_for(AgentType::Custom("atlas")),
                owner_window_label: "win".to_string(),
                cmd_tx: lp.cmd_tx.clone(),
                handshake: tokio_util::sync::CancellationToken::new(),
                state: Arc::clone(&lp.state),
                emitter: EventEmitter::Noop,
                prompt_lock: Arc::new(tokio::sync::Mutex::new(())),
                config_fingerprint: String::new(),
                last_observed_fingerprint: String::new(),
                child_pid: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            },
        );

        let mut lifecycle_rx = lp.state.read().await.in_process_stream().subscribe();
        let lifecycle_db = db.conn.clone();
        let lifecycle_broker = broker.clone();
        let lifecycle_task = tokio::spawn(async move {
            while let Ok(env) = lifecycle_rx.recv().await {
                let _ = crate::acp::lifecycle::handle_event(
                    &lifecycle_db,
                    &mgr,
                    &env,
                    Some(&lifecycle_broker),
                    None,
                )
                .await;
            }
        });

        lp.open_turn("delegated task").await;
        assert!(matches!(
            lp.steer("steer near end").await,
            Ok(SteerOutcome::Injected)
        ));
        // Fallback head queued, then original turn-end notices + original RPC response.
        lp.agent_sends(vec![
            atlas_queue_changed_frame(ATLAS_TEST_FALLBACK_ID),
            grok_chunk(
                "agent_message_chunk",
                "PARENT_FB_HEAD",
                Some(ATLAS_TEST_FALLBACK_ID),
            ),
        ]);
        lp.end_original_prompt();

        lp.until_text("PARENT_FB_HEAD").await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(lp.state.read().await.turns_completed, 0);
        assert!(
            !driver.is_finished(),
            "parent delegation must NOT settle before fallback finishes"
        );
        assert_eq!(broker.pending_count().await, 1);

        // A prompt completion may precede the fallback's final reason.
        // Send both in stream order to exercise the production loop and broker.
        let mut completion_frames = Vec::new();
        if let Some(stop) = prompt_complete_stop {
            let mut frame = atlas_prompt_complete_frame(ATLAS_TEST_FALLBACK_ID);
            frame.1["stopReason"] = serde_json::json!(stop);
            completion_frames.push(frame);
        }
        completion_frames.extend([
            grok_turn_completed_frame(ATLAS_TEST_FALLBACK_ID, fallback_stop),
            // Late chunk and stale queue notification for the same fallback id
            // must not re-arm hold or cause a second completion to parent.
            grok_chunk("agent_message_chunk", "LATE", Some(ATLAS_TEST_FALLBACK_ID)),
            atlas_queue_changed_frame(ATLAS_TEST_FALLBACK_ID),
        ]);
        lp.agent_sends(completion_frames);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), driver)
            .await
            .expect("parent delegation completes after fallback")
            .expect("driver did not panic");
        if expect_success {
            match outcome {
                DelegationOutcome::Ok(success) => {
                    assert!(
                        success.text.contains("PARENT_FB_HEAD"),
                        "parent got: {}",
                        success.text
                    );
                }
                other => panic!("expected Ok outcome, got {other:?}"),
            }
        } else {
            assert!(
                matches!(outcome, DelegationOutcome::Err { .. }),
                "fallback {fallback_stop} must NOT reach parent as success"
            );
        }

        // All loop envelopes up to the single TurnComplete are already
        // broadcast before broker resolution (lifecycle read it first).
        let mut loop_events = Vec::new();
        while let Ok(env) = lp.events.try_recv() {
            loop_events.push(env.payload.clone());
        }
        let turn_completes: Vec<_> = loop_events
            .iter()
            .filter_map(|e| match e {
                AcpEvent::TurnComplete {
                    origin, stop_reason, ..
                } => Some((*origin, stop_reason.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            turn_completes.len(),
            1,
            "exactly one TurnComplete emitted: {turn_completes:?}"
        );
        assert_eq!(turn_completes[0].0, TurnCompletionOrigin::Prompt);
        assert_eq!(turn_completes[0].1, expected_turn_stop);
        assert_eq!(lp.state.read().await.turns_completed, 1);
        assert_eq!(broker.pending_count().await, 0);
        assert_eq!(lp.prompts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(lp.interjects.lock().unwrap().len(), 1);

        lifecycle_task.abort();
        lp.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn atlas_delegation_success_waits_for_fallback_and_delivers_full_result() {
    run_atlas_delegation_case("end_turn", true, "end_turn", None).await;
}

#[tokio::test]
async fn atlas_delegation_fallback_refusal_reaches_parent_as_failure() {
    run_atlas_delegation_case("refusal", false, "refusal", None).await;
}

#[tokio::test]
async fn atlas_delegation_fallback_max_tokens_reaches_parent_as_failure() {
    run_atlas_delegation_case("max_tokens", false, "max_tokens", None).await;
}

#[tokio::test]
async fn atlas_delegation_fallback_cancelled_reaches_parent_as_cancelled() {
    run_atlas_delegation_case("cancelled", false, "cancelled", None).await;
}

#[tokio::test]
async fn atlas_delegation_failure_survives_earlier_prompt_complete() {
    for reason in ["refusal", "max_tokens", "cancelled"] {
        run_atlas_delegation_case(reason, false, reason, Some("end_turn")).await;
    }
}
