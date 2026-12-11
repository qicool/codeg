// Included by manager.rs so pool operations share the manager's lifecycle locks.
impl ConnectionManager {
    #[codeg_macros::boxed_async]
    pub async fn prewarm_settings(&self) -> crate::acp::prewarm::PrewarmSettings {
        self.prewarm.lock().await.settings.clone()
    }

    pub async fn focus_prewarm_workspace(&self, owner: &str, cwd: &std::path::Path) {
        let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        self.prewarm
            .lock()
            .await
            .focus
            .insert(owner.to_string(), (cwd, std::time::Instant::now()));
    }

    #[codeg_macros::boxed_async]
    pub async fn focused_prewarm_workspace(&self, owner: &str) -> Option<PathBuf> {
        self.prewarm
            .lock()
            .await
            .focus
            .get(owner)
            .filter(|(_, touched)| touched.elapsed() < Duration::from_secs(1800))
            .map(|(cwd, _)| cwd.clone())
    }

    /// Reconcile background directories without touching a claimed connection.
    #[codeg_macros::boxed_async]
    pub async fn retain_prewarm_workspaces(&self, owner: &str, directories: &[PathBuf]) {
        let entries = {
            let mut pool = self.prewarm.lock().await;
            let focus = pool
                .focus
                .get(owner)
                .filter(|(_, touched)| touched.elapsed() < Duration::from_secs(1800))
                .map(|(cwd, _)| cwd.clone());
            let ids: Vec<_> = pool
                .entries
                .values()
                .filter(|e| {
                    e.key.owner == owner
                        && !directories.contains(&e.key.cwd)
                        && focus.as_ref() != Some(&e.key.cwd)
                })
                .map(|e| e.id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| pool.entries.remove(&id))
                .collect::<Vec<_>>()
        };
        for entry in entries {
            entry.cancelled.cancel();
            let _ = self.remove_connection(&entry.id, None).await;
        }
    }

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
            pool.session_retry_after.clear();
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
            pool.session_retry_after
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
        use crate::acp::prewarm::{supports_prewarm, PoolEntry, SpareKind};
        if !supports_prewarm(request.agent_type)
            || !std::path::Path::new(&request.working_dir).is_dir()
        {
            return;
        }
        let key = self.prewarm_key(&request).await;
        let (dead, ready) = {
            let connections = self.connections.lock().await;
            let mut dead = std::collections::HashSet::new();
            let mut ready = std::collections::HashSet::new();
            for (id, connection) in connections.iter() {
                let Ok(state) = connection.state.try_read() else {
                    continue;
                };
                if state.prewarmed {
                    if connection.cmd_tx.is_closed()
                        || connection.handshake.is_cancelled()
                        || matches!(
                            state.status,
                            ConnectionStatus::Error | ConnectionStatus::Disconnected
                        )
                    {
                        dead.insert(id.clone());
                    } else if state.prewarm_ready {
                        ready.insert(id.clone());
                    }
                }
            }
            (dead, ready)
        };
        let (jobs, stale) = {
            let mut pool = self.prewarm.lock().await;
            if !pool.settings.allows(request.agent_type) {
                return;
            }
            let now = std::time::Instant::now();
            pool.retry_after.retain(|_, deadline| *deadline > now);
            pool.session_retry_after
                .retain(|_, deadline| *deadline > now);
            if pool.retry_after.contains_key(&key) {
                return;
            }
            let stale_ids: Vec<_> = pool
                .entries
                .values()
                .filter(|entry| {
                    dead.contains(&entry.id)
                        || entry.created.elapsed().as_secs() >= pool.settings.idle_secs
                        || (entry.key.agent == key.agent
                            && entry.key.cwd == key.cwd
                            && entry.key.owner == key.owner
                            && entry.key != key)
                })
                .map(|entry| entry.id.clone())
                .collect();
            let mut stale: Vec<_> = stale_ids
                .into_iter()
                .filter_map(|id| pool.entries.remove(&id))
                .collect();
            let sessions = pool
                .entries
                .values()
                .filter(|e| e.key == key && e.kind == SpareKind::Session)
                .count();
            let kind = if sessions < pool.settings.per_key
                && !pool.session_retry_after.contains_key(&key)
            {
                SpareKind::Session
            } else {
                SpareKind::Process
            };
            let count = pool
                .entries
                .values()
                .filter(|e| e.key == key && e.kind == kind)
                .count();
            // A newly focused directory must not wait for old background
            // spares to expire when the global budget is full.
            let focused = pool.focus.get(&key.owner).is_some_and(|(cwd, touched)| {
                *cwd == key.cwd && touched.elapsed() < Duration::from_secs(1800)
            });
            // Fill new-session coverage first. Extra initialized-only spares
            // for historical loads use spare budget after the blank is ready.
            let process_can_fill = kind != SpareKind::Process
                || pool.session_retry_after.contains_key(&key)
                || pool
                    .entries
                    .values()
                    .any(|e| e.key == key && e.kind == SpareKind::Session && ready.contains(&e.id));
            let missing = if process_can_fill {
                pool.settings.per_key.saturating_sub(count).min(1)
            } else {
                0
            };
            if missing > 0 && kind == SpareKind::Session {
                let needed = missing.saturating_sub(
                    pool.settings
                        .max_connections
                        .saturating_sub(pool.entries.len()),
                );
                let mut candidates: Vec<_> = pool
                    .entries
                    .values()
                    .filter(|e| {
                        e.key.owner == key.owner
                            && (e.kind == SpareKind::Process || (focused && e.key.cwd != key.cwd))
                    })
                    .map(|e| (e.kind == SpareKind::Session, e.created, e.id.clone()))
                    .collect();
                candidates.sort_by_key(|(session, created, _)| (*session, *created));
                for (_, _, id) in candidates.into_iter().take(needed) {
                    if let Some(entry) = pool.entries.remove(&id) {
                        stale.push(entry);
                    }
                }
            }
            let wanted = missing.min(
                pool.settings
                    .max_connections
                    .saturating_sub(pool.entries.len()),
            );
            let mut jobs = Vec::new();
            for _ in 0..wanted {
                let id = uuid::Uuid::new_v4().to_string();
                let cancelled = tokio_util::sync::CancellationToken::new();
                let claimed = tokio_util::sync::CancellationToken::new();
                let (bind, binding) = tokio::sync::oneshot::channel();
                pool.entries.insert(
                    id.clone(),
                    PoolEntry {
                        id: id.clone(),
                        key: key.clone(),
                        kind,
                        created: now,
                        cancelled: cancelled.clone(),
                        claimed: claimed.clone(),
                        bind: Some(bind),
                    },
                );
                jobs.push((
                    id,
                    cancelled,
                    claimed,
                    pool.slots.clone(),
                    now + Duration::from_secs(pool.settings.idle_secs),
                    binding,
                    kind,
                ));
            }
            (jobs, stale)
        };
        for entry in stale {
            entry.cancelled.cancel();
            let _ = self.remove_connection(&entry.id, None).await;
        }
        for (id, cancelled, claimed, slots, deadline, binding, kind) in jobs {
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
                        None,
                        BTreeMap::new(),
                        crate::acp::connection::SpawnSeed {
                            prewarm_id: Some(id.clone()),
                            prewarm_cancel: Some(cancelled.clone()),
                            prewarm_bind: Some(binding),
                            prewarm_session: kind == SpareKind::Session,
                            ..Default::default()
                        },
                    ) => result,
                };
                let mut ready = false;
                if result.is_ok() {
                    // Both kinds reach a binding barrier; blank spares have
                    // already completed session/new and catalog setup there.
                    while !cancelled.is_cancelled()
                        && std::time::Instant::now() < deadline
                        && started.elapsed() < Duration::from_secs(120)
                    {
                        if claimed.is_cancelled() {
                            return;
                        }
                        if let Some((state, _)) = manager.get_state_and_emitter(&id).await {
                            let state = state.read().await;
                            if state.prewarm_ready && state.status == ConnectionStatus::Connected {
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
                    tracing::info!(target: "codeg_lib::acp::manager", "[ACP] prewarm ready connection={} kind={:?} elapsed_ms={}", id, kind, started.elapsed().as_millis());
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
                    if !ready && owns {
                        let retry = if kind == SpareKind::Session {
                            &mut pool.session_retry_after
                        } else {
                            &mut pool.retry_after
                        };
                        retry.insert(key, std::time::Instant::now() + Duration::from_secs(60));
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
    async fn claim_prewarm(
        &self,
        request: &crate::acp::prewarm::PrewarmRequest,
        binding: crate::acp::prewarm::SessionBinding,
    ) -> Option<(String, tokio::sync::oneshot::Receiver<()>)> {
        {
            let pool = self.prewarm.lock().await;
            if !pool.settings.allows(request.agent_type)
                || !pool.entries.values().any(|entry| {
                    entry.key.agent == request.agent_type && entry.key.owner == request.owner
                })
            {
                return None;
            }
        }
        let key = self.prewarm_key(request).await;
        let mut pool = self.prewarm.lock().await;
        if !pool.settings.allows(request.agent_type) {
            return None;
        }
        let mut connections = self.connections.lock().await;
        let id = pool
            .entries
            .values()
            .filter_map(|entry| {
                if entry.key != key
                    || (binding.session_id.is_some()
                        && entry.kind != crate::acp::prewarm::SpareKind::Process)
                    || entry.cancelled.is_cancelled()
                    || entry.bind.as_ref().is_none_or(|bind| bind.is_closed())
                    || entry.created.elapsed().as_secs() >= pool.settings.idle_secs
                {
                    return None;
                }
                let conn = connections.get(&entry.id)?;
                let state = conn.state.try_read().ok()?;
                (state.prewarmed
                    && state.external_id.is_none()
                    && !conn.cmd_tx.is_closed()
                    && !conn.handshake.is_cancelled()
                    && !matches!(
                        state.status,
                        ConnectionStatus::Error | ConnectionStatus::Disconnected
                    )
                    && conn.config_fingerprint == key.fingerprint)
                    .then(|| {
                        (
                            (
                                state.prewarm_ready,
                                entry.kind == crate::acp::prewarm::SpareKind::Session,
                            ),
                            entry.id.clone(),
                        )
                    })
            })
            .max_by_key(|(ready, _)| *ready)?
            .1;
        let conn = connections.get_mut(&id)?;
        let session_started = {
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
            let session_started = state.install_session_started_signal();
            let mut entry = pool.entries.remove(&id)?;
            if entry.bind.take()?.send(binding).is_err() {
                state.prewarmed = true;
                entry.cancelled.cancel();
                conn.handshake.cancel();
                return None;
            }
            entry.claimed.cancel();
            session_started
        };
        tracing::info!(target: "codeg_lib::acp::manager", "[ACP] prewarm claimed connection={}", id);
        Some((id, session_started))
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
        }
    }

    fn binding() -> crate::acp::prewarm::SessionBinding {
        crate::acp::prewarm::SessionBinding {
            session_id: Some("old-history".into()),
            mode: Some("plan".into()),
            values: BTreeMap::from([("model".into(), "saved-model".into())]),
        }
    }

    async fn reserve(
        manager: &ConnectionManager,
        request: &PrewarmRequest,
    ) -> (
        tokio::sync::mpsc::Receiver<ConnectionCommand>,
        tokio::sync::oneshot::Receiver<crate::acp::prewarm::SessionBinding>,
    ) {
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
        let (bind, binding) = tokio::sync::oneshot::channel();
        manager.prewarm.lock().await.entries.insert(
            "spare".into(),
            PoolEntry {
                id: "spare".into(),
                key,
                kind: crate::acp::prewarm::SpareKind::Process,
                created: std::time::Instant::now(),
                cancelled: CancellationToken::new(),
                claimed: CancellationToken::new(),
                bind: Some(bind),
            },
        );
        (rx, binding)
    }

    #[tokio::test]
    async fn blank_spares_are_new_only_and_single_use() {
        let manager = ConnectionManager::new();
        let request = request();
        let (_commands, receiver) = reserve(&manager, &request).await;
        manager
            .prewarm
            .lock()
            .await
            .entries
            .get_mut("spare")
            .unwrap()
            .kind = crate::acp::prewarm::SpareKind::Session;
        assert!(
            manager.claim_prewarm(&request, binding()).await.is_none(),
            "history never takes a blank session"
        );
        let new = || crate::acp::prewarm::SessionBinding {
            session_id: None,
            mode: Some("plan".into()),
            values: BTreeMap::new(),
        };
        assert!(manager.claim_prewarm(&request, new()).await.is_some());
        let bound = receiver.await.unwrap();
        assert!(bound.session_id.is_none());
        assert_eq!(bound.mode.as_deref(), Some("plan"));
        assert!(manager.claim_prewarm(&request, new()).await.is_none());
    }

    #[tokio::test]
    async fn failed_blank_preparation_falls_back_to_process_spares() {
        let manager = ConnectionManager::new();
        let request = request();
        let key = manager.prewarm_key(&request).await;
        {
            let mut pool = manager.prewarm.lock().await;
            pool.slots = Arc::new(tokio::sync::Semaphore::new(0));
            pool.session_retry_after
                .insert(key, std::time::Instant::now() + Duration::from_secs(60));
        }
        manager.ensure_prewarm(request).await;
        assert_eq!(
            manager
                .prewarm
                .lock()
                .await
                .entries
                .values()
                .next()
                .unwrap()
                .kind,
            crate::acp::prewarm::SpareKind::Process
        );
        manager.disconnect_all().await;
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

    #[tokio::test]
    async fn each_fill_pass_reserves_one_spare_before_extra_capacity() {
        let manager = ConnectionManager::new();
        {
            let mut pool = manager.prewarm.lock().await;
            pool.settings.per_key = 3;
            pool.settings.max_connections = 3;
            pool.slots = Arc::new(tokio::sync::Semaphore::new(0));
        }
        for owner in ["first", "second", "third"] {
            let mut request = request();
            request.owner = owner.into();
            manager.ensure_prewarm(request).await;
        }
        let pool = manager.prewarm.lock().await;
        assert_eq!(pool.entries.len(), 3);
        assert_eq!(
            pool.entries
                .values()
                .map(|entry| &entry.key.owner)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            3
        );
        drop(pool);
        manager.disconnect_all().await;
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
    async fn focused_directory_displaces_only_background_spares() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        manager
            .prewarm
            .lock()
            .await
            .entries
            .get_mut("spare")
            .unwrap()
            .kind = crate::acp::prewarm::SpareKind::Session;
        let cancel = manager.prewarm.lock().await.entries["spare"]
            .cancelled
            .clone();
        let directory = tempfile::tempdir().unwrap();
        let mut foreground = request.clone();
        foreground.working_dir = directory.path().to_string_lossy().into_owned();
        {
            let mut pool = manager.prewarm.lock().await;
            pool.settings.max_connections = 1;
            pool.slots = Arc::new(tokio::sync::Semaphore::new(0));
        }
        // A background pass may not evict the already prepared directory.
        manager.ensure_prewarm(foreground.clone()).await;
        assert!(!cancel.is_cancelled());
        manager
            .focus_prewarm_workspace(&request.owner, directory.path())
            .await;
        manager.ensure_prewarm(foreground.clone()).await;
        assert!(cancel.is_cancelled());
        assert!(manager.get_state("spare").await.is_none());
        let key = manager.prewarm_key(&foreground).await;
        assert_eq!(
            manager
                .prewarm
                .lock()
                .await
                .entries
                .values()
                .next()
                .unwrap()
                .key,
            key
        );
        manager.disconnect_all().await;
    }

    #[tokio::test]
    async fn blank_coverage_displaces_extra_process_spares_within_the_shared_budget() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        let cancel = manager.prewarm.lock().await.entries["spare"]
            .cancelled
            .clone();
        let mut other = request.clone();
        other.agent_type = AgentType::DeepSeek;
        {
            let mut pool = manager.prewarm.lock().await;
            pool.settings.max_connections = 1;
            pool.slots = Arc::new(tokio::sync::Semaphore::new(0));
        }
        manager.ensure_prewarm(other).await;
        let pool = manager.prewarm.lock().await;
        assert!(cancel.is_cancelled());
        assert_eq!(pool.entries.len(), 1);
        let entry = pool.entries.values().next().unwrap();
        assert_eq!(entry.kind, crate::acp::prewarm::SpareKind::Session);
        assert_eq!(entry.key.agent, AgentType::DeepSeek);
        drop(pool);
        manager.disconnect_all().await;
    }

    #[tokio::test]
    async fn maintenance_preserves_new_focus_and_claimed_sessions() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        let cwd = std::path::Path::new(&request.working_dir);
        manager.focus_prewarm_workspace(&request.owner, cwd).await;
        manager.retain_prewarm_workspaces(&request.owner, &[]).await;
        assert!(manager.prewarm.lock().await.entries.contains_key("spare"));
        assert!(manager.claim_prewarm(&request, binding()).await.is_some());
        manager.prewarm.lock().await.focus.clear();
        manager.retain_prewarm_workspaces(&request.owner, &[]).await;
        assert!(manager.get_state("spare").await.is_some());
    }

    #[tokio::test]
    async fn deselected_agents_do_not_reserve_or_claim() {
        let manager = ConnectionManager::new();
        let request = request();
        manager.prewarm.lock().await.settings.agents.clear();
        manager.ensure_prewarm(request.clone()).await;
        assert!(manager.prewarm.lock().await.entries.is_empty());
        let _rx = reserve(&manager, &request).await;
        assert!(manager.claim_prewarm(&request, binding()).await.is_none());
    }

    #[tokio::test]
    async fn startup_canonical_paths_match_ui_paths() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        let mut canonical = request.clone();
        canonical.working_dir = std::fs::canonicalize(&request.working_dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            manager.prewarm_key(&request).await,
            manager.prewarm_key(&canonical).await
        );
        assert!(manager.claim_prewarm(&canonical, binding()).await.is_some());
    }

    #[tokio::test]
    async fn claim_prefers_a_ready_spare_over_an_initializing_one() {
        let manager = ConnectionManager::new();
        let request = request();
        let _first = reserve(&manager, &request).await;
        {
            let mut connections = manager.connections.lock().await;
            let connection = connections.remove("spare").unwrap();
            connections.insert("initializing".into(), connection);
            let mut pool = manager.prewarm.lock().await;
            let mut entry = pool.entries.remove("spare").unwrap();
            entry.id = "initializing".into();
            pool.entries.insert("initializing".into(), entry);
        }
        let _second = reserve(&manager, &request).await;
        manager
            .get_state("spare")
            .await
            .unwrap()
            .write()
            .await
            .prewarm_ready = true;
        assert_eq!(
            manager.claim_prewarm(&request, binding()).await.unwrap().0,
            "spare"
        );
    }

    #[tokio::test]
    async fn maintenance_replaces_an_exited_spare_before_its_ttl() {
        let manager = ConnectionManager::new();
        let request = request();
        let (commands, _binding) = reserve(&manager, &request).await;
        let cancel = manager.prewarm.lock().await.entries["spare"]
            .cancelled
            .clone();
        drop(commands);
        manager.prewarm.lock().await.slots = Arc::new(tokio::sync::Semaphore::new(0));
        manager.ensure_prewarm(request).await;
        assert!(cancel.is_cancelled());
        let pool = manager.prewarm.lock().await;
        assert_eq!(pool.entries.len(), 1);
        assert!(!pool.entries.contains_key("spare"));
        drop(pool);
        manager.disconnect_all().await;
    }

    #[tokio::test]
    async fn only_one_concurrent_claim_can_own_a_spare() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        assert!(manager.list_connections().await.is_empty());
        let (a, b) = tokio::join!(
            manager.claim_prewarm(&request, binding()),
            manager.claim_prewarm(&request, binding())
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
    async fn claim_delivers_original_history_and_preferences_once() {
        let manager = ConnectionManager::new();
        let request = request();
        let (_commands, bound) = reserve(&manager, &request).await;
        let (id, _started) = manager.claim_prewarm(&request, binding()).await.unwrap();
        assert_eq!(id, "spare");
        let bound = bound.await.unwrap();
        assert_eq!(bound.session_id.as_deref(), Some("old-history"));
        assert_eq!(bound.mode.as_deref(), Some("plan"));
        assert_eq!(bound.values["model"], "saved-model");
        assert!(manager.claim_prewarm(&request, binding()).await.is_none());
    }

    #[tokio::test]
    async fn dropped_binding_receiver_cannot_be_claimed() {
        let manager = ConnectionManager::new();
        let request = request();
        let (_commands, bound) = reserve(&manager, &request).await;
        drop(bound);
        assert!(manager.claim_prewarm(&request, binding()).await.is_none());
    }

    #[tokio::test]
    async fn concurrent_reopens_share_one_claimed_connection() {
        let manager = ConnectionManager::new();
        let request = request();
        let (_commands, bound) = reserve(&manager, &request).await;
        let state = manager.get_state("spare").await.unwrap();
        let driver = tokio::spawn(async move {
            let binding = bound.await.unwrap();
            tokio::task::yield_now().await;
            state.write().await.apply_event(&AcpEvent::SessionStarted {
                session_id: binding.session_id.unwrap(),
            });
        });
        let reopen = || {
            manager.spawn_agent_seeded(
                request.agent_type,
                Some(request.working_dir.clone()),
                Some("old-history".into()),
                request.runtime_env.clone(),
                request.owner.clone(),
                EventEmitter::Noop,
                None,
                BTreeMap::new(),
                crate::acp::connection::SpawnSeed {
                    use_prewarm: true,
                    ..Default::default()
                },
            )
        };
        let (first, second) = tokio::join!(reopen(), reopen());
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first.connection_id, "spare");
        assert_eq!(second.connection_id, "spare");
        assert_ne!(first.reused, second.reused);
        driver.await.unwrap();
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
        assert!(manager.claim_prewarm(&request, binding()).await.is_none());
        std::fs::remove_file(dir.join("opencode.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn mismatched_owner_cwd_and_env_cannot_claim() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        let mut variants = vec![request.clone(); 3];
        variants[0].owner = "other".into();
        variants[1].working_dir.push_str("/other");
        variants[2]
            .runtime_env
            .insert("MODEL".into(), "other".into());
        for other in variants {
            assert!(manager.claim_prewarm(&other, binding()).await.is_none());
        }
        assert!(manager.claim_prewarm(&request, binding()).await.is_some());
    }

    #[tokio::test]
    async fn cancelled_initialization_cannot_be_handed_to_a_user() {
        let manager = ConnectionManager::new();
        let request = request();
        let _rx = reserve(&manager, &request).await;
        manager.connections.lock().await["spare"].handshake.cancel();
        assert!(manager.claim_prewarm(&request, binding()).await.is_none());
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
        assert!(manager.claim_prewarm(&request, binding()).await.is_none());
        manager
            .prewarm
            .lock()
            .await
            .entries
            .get_mut("spare")
            .unwrap()
            .created = std::time::Instant::now();
        drop(rx);
        assert!(manager.claim_prewarm(&request, binding()).await.is_none());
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
        assert!(manager.claim_prewarm(&request, binding()).await.is_none());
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
