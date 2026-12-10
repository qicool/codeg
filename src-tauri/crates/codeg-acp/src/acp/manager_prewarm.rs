// Included by manager.rs so pool operations share the manager's lifecycle locks.
impl ConnectionManager {
    async fn prewarm_key(
        &self,
        request: &crate::acp::prewarm::PrewarmRequest,
    ) -> crate::acp::prewarm::PoolKey {
        let mut key = request.key().await;
        if let Some(injection) = self.delegation_snapshot() {
            let authoring = injection.authoring.snapshot().await;
            key.companion_config = format!(
                "{:?}",
                (
                    injection.broker.config_snapshot().await.enabled,
                    injection.feedback.is_enabled().await,
                    injection.ask.is_enabled().await,
                    injection.sessions.is_enabled().await,
                    authoring.automations_enabled,
                    authoring.work_tasks_enabled,
                    injection.browser.is_enabled().await,
                    injection.browser.is_eval_enabled().await,
                    injection.computer.is_enabled().await,
                    injection.computer.is_launch_enabled().await,
                    injection.computer.is_clipboard_enabled().await,
                    injection
                        .agent_availability
                        .disabled_agent_wire_slugs()
                        .await,
                )
            );
        }
        key
    }

    #[codeg_macros::boxed_async]
    pub async fn configure_prewarm(&self, settings: crate::acp::prewarm::PrewarmSettings) {
        if settings.validate().is_err() {
            return;
        }
        let entries = {
            let mut pool = self.prewarm.lock().await;
            if pool.settings == settings {
                return;
            }
            // Close the old queue before replacing it; queued initializers
            // cannot start against obsolete settings.
            pool.slots.close();
            pool.slots = Arc::new(tokio::sync::Semaphore::new(settings.concurrency));
            pool.settings = settings;
            pool.retry_after.clear();
            std::mem::take(&mut pool.entries)
        };
        for (_, entry) in entries {
            entry.cancelled.cancel();
            let _ = self.remove_connection(&entry.id, None).await;
        }
    }

    pub async fn invalidate_prewarm(&self, agent: AgentType, cwd: &std::path::Path) {
        let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let entries = {
            let mut pool = self.prewarm.lock().await;
            let ids: Vec<_> = pool
                .entries
                .values()
                .filter(|e| e.key.agent == agent && e.key.cwd == cwd)
                .map(|e| e.id.clone())
                .collect();
            pool.retry_after
                .retain(|key, _| key.agent != agent || key.cwd != cwd);
            ids.into_iter()
                .filter_map(|id| pool.entries.remove(&id))
                .collect::<Vec<_>>()
        };
        for entry in entries {
            entry.cancelled.cancel();
            let _ = self.remove_connection(&entry.id, None).await;
        }
    }

    /// Prefill is deliberately separate from spawn_agent: task/CLI/delegation
    /// callers never consume or create ordinary UI pool entries.
    pub async fn ensure_prewarm(&self, request: crate::acp::prewarm::PrewarmRequest) {
        use crate::acp::prewarm::{supports_prewarm, PoolEntry};
        if !supports_prewarm(request.agent_type)
            || !std::path::Path::new(&request.working_dir).is_dir()
        {
            return;
        }
        let key = self.prewarm_key(&request).await;
        let (jobs, stale) = {
            let mut pool = self.prewarm.lock().await;
            if !pool.settings.enabled {
                return;
            }
            let now = std::time::Instant::now();
            pool.retry_after.retain(|_, deadline| *deadline > now);
            if pool.retry_after.contains_key(&key) {
                return;
            }
            let stale_ids: Vec<_> = pool
                .entries
                .values()
                .filter(|entry| {
                    entry.created.elapsed().as_secs() >= pool.settings.idle_secs
                        || (entry.key.agent == key.agent
                            && entry.key.cwd == key.cwd
                            && entry.key.owner == key.owner
                            && entry.key != key)
                })
                .map(|entry| entry.id.clone())
                .collect();
            let stale: Vec<_> = stale_ids
                .into_iter()
                .filter_map(|id| pool.entries.remove(&id))
                .collect();
            let count = pool.entries.values().filter(|e| e.key == key).count();
            let wanted = pool.settings.per_key.saturating_sub(count).min(
                pool.settings
                    .max_connections
                    .saturating_sub(pool.entries.len()),
            );
            let mut jobs = Vec::new();
            for _ in 0..wanted {
                let id = uuid::Uuid::new_v4().to_string();
                let cancelled = tokio_util::sync::CancellationToken::new();
                let claimed = tokio_util::sync::CancellationToken::new();
                pool.entries.insert(
                    id.clone(),
                    PoolEntry {
                        id: id.clone(),
                        key: key.clone(),
                        created: now,
                        cancelled: cancelled.clone(),
                        claimed: claimed.clone(),
                    },
                );
                jobs.push((
                    id,
                    cancelled,
                    claimed,
                    pool.slots.clone(),
                    now + Duration::from_secs(pool.settings.idle_secs),
                ));
            }
            (jobs, stale)
        };
        for entry in stale {
            entry.cancelled.cancel();
            let _ = self.remove_connection(&entry.id, None).await;
        }
        for (id, cancelled, claimed, slots, deadline) in jobs {
            let manager = self.clone_ref();
            let request = request.clone();
            let key = key.clone();
            tokio::spawn(async move {
                let _permit = tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => return,
                    _ = tokio::time::sleep_until(deadline.into()) => {
                        manager.prewarm.lock().await.entries.remove(&id);
                        return;
                    },
                    permit = slots.acquire_owned() => match permit { Ok(p) => p, Err(_) => return },
                };
                if cancelled.is_cancelled() {
                    return;
                }
                let started = std::time::Instant::now();
                let result = tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => Err(AcpError::ProcessExited),
                    _ = tokio::time::sleep_until(deadline.into()) => {
                        cancelled.cancel();
                        Err(AcpError::ProbeTimedOut)
                    },
                    result = manager.spawn_agent_seeded(
                        request.agent_type,
                        Some(request.working_dir),
                        None,
                        request.runtime_env,
                        request.owner,
                        request.emitter,
                        request.mode,
                        request.values,
                        crate::acp::connection::SpawnSeed {
                            prewarm_id: Some(id.clone()),
                            prewarm_cancel: Some(cancelled.clone()),
                            ..Default::default()
                        },
                    ) => result,
                };
                let mut ready = false;
                if result.is_ok() {
                    // SessionStarted is too early: model/mode replay finishes at
                    // selectors_ready. Never advertise full readiness before it.
                    while !cancelled.is_cancelled()
                        && std::time::Instant::now() < deadline
                        && started.elapsed() < Duration::from_secs(120)
                    {
                        if claimed.is_cancelled() {
                            return;
                        }
                        if let Some((state, _)) = manager.get_state_and_emitter(&id).await {
                            let state = state.read().await;
                            if state.selectors_ready
                                && state.external_id.is_some()
                                && state.status == ConnectionStatus::Connected
                            {
                                ready = true;
                                break;
                            }
                            if matches!(
                                state.status,
                                ConnectionStatus::Error | ConnectionStatus::Disconnected
                            ) {
                                break;
                            }
                        } else {
                            break;
                        }
                        tokio::select! {
                            _ = claimed.cancelled() => return,
                            _ = cancelled.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                        }
                    }
                }
                drop(_permit);
                if ready {
                    tracing::info!(target: "codeg_lib::acp::manager", "[ACP] prewarm ready connection={} elapsed_ms={}", id, started.elapsed().as_millis());
                    tokio::select! {
                        _ = claimed.cancelled() => return,
                        _ = cancelled.cancelled() => {},
                        _ = tokio::time::sleep_until(deadline.into()) => {},
                    }
                }
                // Claim and expiry race under the pool mutex. Once removed by
                // a claim, a worker must never tear down the user's session.
                let owns = {
                    let mut pool = manager.prewarm.lock().await;
                    if claimed.is_cancelled() {
                        return;
                    }
                    let owns = pool.entries.remove(&id).is_some();
                    if !ready && !cancelled.is_cancelled() && owns {
                        pool.retry_after
                            .insert(key, std::time::Instant::now() + Duration::from_secs(60));
                    }
                    owns || cancelled.is_cancelled()
                };
                if owns {
                    cancelled.cancel();
                    let _ = manager.remove_connection(&id, None).await;
                }
            });
        }
    }

    /// Atomic single-consumer handoff, including an already-started handshake.
    pub async fn claim_prewarm(
        &self,
        request: &crate::acp::prewarm::PrewarmRequest,
    ) -> Option<String> {
        let key = self.prewarm_key(request).await;
        let mut pool = self.prewarm.lock().await;
        if !pool.settings.enabled {
            return None;
        }
        let mut connections = self.connections.lock().await;
        let id = pool.entries.values().find_map(|entry| {
            if entry.key != key
                || entry.cancelled.is_cancelled()
                || entry.created.elapsed().as_secs() >= pool.settings.idle_secs
            {
                return None;
            }
            let conn = connections.get(&entry.id)?;
            let state = conn.state.try_read().ok()?;
            (state.prewarmed
                && !conn.cmd_tx.is_closed()
                && !conn.handshake.is_cancelled()
                && !matches!(
                    state.status,
                    ConnectionStatus::Error | ConnectionStatus::Disconnected
                )
                && conn.config_fingerprint == key.fingerprint)
                .then(|| entry.id.clone())
        })?;
        let conn = connections.get_mut(&id)?;
        {
            let mut state = conn.state.write().await;
            if conn.handshake.is_cancelled()
                || conn.cmd_tx.is_closed()
                || matches!(
                    state.status,
                    ConnectionStatus::Error | ConnectionStatus::Disconnected
                )
            {
                return None;
            }
            state.prewarmed = false;
            state.last_activity_at = chrono::Utc::now();
        }
        let entry = pool.entries.remove(&id)?;
        entry.claimed.cancel();
        tracing::info!(target: "codeg_lib::acp::manager", "[ACP] prewarm claimed connection={}", id);
        Some(id)
    }
}

#[cfg(test)]
mod prewarm_tests {
    use super::*;
    use crate::acp::prewarm::{PoolEntry, PrewarmRequest, PrewarmSettings};
    use tokio_util::sync::CancellationToken;

    fn request() -> PrewarmRequest {
        PrewarmRequest {
            agent_type: AgentType::Codex,
            working_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            runtime_env: BTreeMap::new(),
            owner: "test-window".into(),
            emitter: EventEmitter::Noop,
            mode: None,
            values: BTreeMap::new(),
        }
    }

    async fn reserve(
        manager: &ConnectionManager,
        request: &PrewarmRequest,
    ) -> tokio::sync::mpsc::Receiver<ConnectionCommand> {
        let rx = manager
            .insert_test_connection_live(
                "spare",
                request.agent_type,
                Some(request.working_dir.clone().into()),
                EventEmitter::Noop,
            )
            .await;
        let key = manager.prewarm_key(request).await;
        {
            let mut connections = manager.connections.lock().await;
            let conn = connections.get_mut("spare").unwrap();
            conn.config_fingerprint = key.fingerprint.clone();
            conn.state.write().await.prewarmed = true;
        }
        manager.prewarm.lock().await.entries.insert(
            "spare".into(),
            PoolEntry {
                id: "spare".into(),
                key,
                created: std::time::Instant::now(),
                cancelled: CancellationToken::new(),
                claimed: CancellationToken::new(),
            },
        );
        rx
    }

    #[tokio::test]
    async fn reservations_obey_limits_and_disabled_pool_does_not_enqueue() {
        let manager = ConnectionManager::new();
        {
            let mut pool = manager.prewarm.lock().await;
            pool.settings.max_connections = 2;
            pool.slots = Arc::new(tokio::sync::Semaphore::new(0));
        }
        let request = request();
        manager.ensure_prewarm(request.clone()).await;
        manager.ensure_prewarm(request.clone()).await;
        assert_eq!(manager.prewarm.lock().await.entries.len(), 1);
        let mut other = request.clone();
        other.owner = "other-window".into();
        manager.ensure_prewarm(other).await;
        let mut third = request.clone();
        third.owner = "third-window".into();
        manager.ensure_prewarm(third).await;
        assert_eq!(manager.prewarm.lock().await.entries.len(), 2);
        manager
            .configure_prewarm(PrewarmSettings {
                enabled: false,
                ..Default::default()
            })
            .await;
        manager.ensure_prewarm(request).await;
        assert!(manager.prewarm.lock().await.entries.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn queued_reservations_expire_without_starting_a_process() {
        let manager = ConnectionManager::new();
        {
            let mut pool = manager.prewarm.lock().await;
            pool.settings.idle_secs = 60;
            pool.slots = Arc::new(tokio::sync::Semaphore::new(0));
        }
        manager.ensure_prewarm(request()).await;
        assert_eq!(manager.prewarm.lock().await.entries.len(), 1);
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        assert!(manager.prewarm.lock().await.entries.is_empty());
        assert!(manager.connections.lock().await.is_empty());
    }

    #[tokio::test]
    async fn only_one_concurrent_claim_can_own_a_spare() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        assert!(manager.list_connections().await.is_empty());
        let (a, b) = tokio::join!(
            manager.claim_prewarm(&request),
            manager.claim_prewarm(&request)
        );
        assert_eq!(usize::from(a.is_some()) + usize::from(b.is_some()), 1);
        assert!(
            !manager
                .get_state("spare")
                .await
                .unwrap()
                .read()
                .await
                .prewarmed
        );
    }

    #[tokio::test]
    async fn project_configuration_change_invalidates_the_key() {
        let manager = ConnectionManager::new();
        let mut request = request();
        let dir = std::env::temp_dir().join(format!("codeg-prewarm-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        request.working_dir = dir.to_string_lossy().into_owned();
        let _rx = reserve(&manager, &request).await;
        std::fs::write(dir.join("opencode.json"), r#"{"model":"changed"}"#).unwrap();
        assert!(manager.claim_prewarm(&request).await.is_none());
        std::fs::remove_file(dir.join("opencode.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn mismatched_owner_cwd_env_and_selection_cannot_claim() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        let mut variants = vec![request.clone(); 5];
        variants[0].owner = "other".into();
        variants[1].working_dir.push_str("/other");
        variants[2]
            .runtime_env
            .insert("MODEL".into(), "other".into());
        variants[3].mode = Some("plan".into());
        variants[4].values.insert("model".into(), "other".into());
        for other in variants {
            assert!(manager.claim_prewarm(&other).await.is_none());
        }
        assert!(manager.claim_prewarm(&request).await.is_some());
    }

    #[tokio::test]
    async fn cancelled_initialization_cannot_be_handed_to_a_user() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        manager.connections.lock().await["spare"].handshake.cancel();
        assert!(manager.claim_prewarm(&request).await.is_none());
    }

    #[tokio::test]
    async fn expired_and_dead_connections_are_not_claimed() {
        let manager = ConnectionManager::new();
        let request = request();
        let rx = reserve(&manager, &request).await;
        manager
            .prewarm
            .lock()
            .await
            .entries
            .get_mut("spare")
            .unwrap()
            .created -= Duration::from_secs(901);
        assert!(manager.claim_prewarm(&request).await.is_none());
        manager
            .prewarm
            .lock()
            .await
            .entries
            .get_mut("spare")
            .unwrap()
            .created = std::time::Instant::now();
        drop(rx);
        assert!(manager.claim_prewarm(&request).await.is_none());
    }

    #[tokio::test]
    async fn disabling_or_manual_reconnect_cancels_spares() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        let cancel = manager.prewarm.lock().await.entries["spare"]
            .cancelled
            .clone();
        manager
            .configure_prewarm(PrewarmSettings {
                enabled: false,
                ..Default::default()
            })
            .await;
        assert!(cancel.is_cancelled());
        assert!(manager.get_state("spare").await.is_none());
        manager.configure_prewarm(PrewarmSettings::default()).await;
        let _rx2 = reserve(&manager, &request).await;
        manager
            .invalidate_prewarm(
                request.agent_type,
                std::path::Path::new(&request.working_dir),
            )
            .await;
        assert!(manager.claim_prewarm(&request).await.is_none());
    }

    #[tokio::test]
    async fn teardown_cancels_pending_reservations() {
        for scope in 0..3 {
            let manager = ConnectionManager::new();
            let request = request();
            let _rx = reserve(&manager, &request).await;
            manager.connections.lock().await.remove("spare");
            let cancel = manager.prewarm.lock().await.entries["spare"]
                .cancelled
                .clone();
            match scope {
                0 => {
                    manager.disconnect_by_agent_type(request.agent_type).await;
                }
                1 => {
                    manager.disconnect_by_owner_window(&request.owner).await;
                }
                _ => {
                    manager.disconnect_all().await;
                }
            }
            assert!(cancel.is_cancelled());
            assert!(manager.prewarm.lock().await.entries.is_empty());
        }
    }
}
