use crate::state::{HealthMetrics, HealthState, RecoveryState, RuntimePhase, ServiceStateEvent};
use crate::store::prelude::*;
use crate::transport::client::McpConnection;
use std::sync::Arc;

/// Bounds the failure-path teardown at every connect span exit. The
/// ownership proof must survive a wedged transport: the window expiring
/// mid-disconnect still counts as current (the ptr_eq check passed before
/// the await), so failure accounting is never swallowed by a stalled
/// cleanup.
const FAILURE_CLEANUP_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

impl MCPStore {
    pub(crate) async fn connect_service_internal(
        &self,
        instance_id: InstanceId,
        automatic_retry: bool,
    ) -> Result<()> {
        let instance = self
            .kernel
            .control
            .registry
            .find_instance(instance_id)
            .await
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
        if self.is_openapi_virtual_instance(instance_id).await? {
            let state = self
                .kernel
                .control
                .state
                .get(instance_id)
                .await?
                .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
            if automatic_retry && state.phase == RuntimePhase::Running {
                return Ok(());
            }
            if automatic_retry {
                self.kernel
                    .control
                    .state
                    .dispatch(
                        instance_id,
                        ServiceStateEvent::RecoveryProbeStarted {
                            attempt: match state.recovery {
                                RecoveryState::Waiting { attempt, .. } => attempt,
                                _ => {
                                    return Err(Error::new(
                                        FailureCode::Internal,
                                        format!(
                                        "Service instance has no scheduled recovery: {instance_id}"
                                    ),
                                    ));
                                }
                            },
                        },
                        Self::now_timestamp(),
                    )
                    .await?;
            } else {
                self.kernel
                    .control
                    .state
                    .dispatch(
                        instance_id,
                        ServiceStateEvent::StartRequested,
                        Self::now_timestamp(),
                    )
                    .await?;
            }
            let import = self
                .get_openapi_import(&instance.service_name)
                .await?
                .ok_or_else(|| {
                    Error::new(
                        FailureCode::Internal,
                        format!("OpenAPI import not found for instance {instance_id}"),
                    )
                })?;
            let tools = crate::openapi_runtime::openapi_tool_infos(&import);
            let tool_count = tools.len();
            self.kernel
                .control
                .state
                .dispatch(
                    instance_id,
                    ServiceStateEvent::TransportConnected,
                    Self::now_timestamp(),
                )
                .await?;
            self.kernel
                .control
                .state
                .dispatch(
                    instance_id,
                    ServiceStateEvent::ToolSyncStarted,
                    Self::now_timestamp(),
                )
                .await?;
            self.kernel
                .control
                .state
                .dispatch(
                    instance_id,
                    ServiceStateEvent::ToolSyncSucceeded {
                        tools: tools.iter().map(|tool| tool.name.clone()).collect(),
                    },
                    Self::now_timestamp(),
                )
                .await?;
            let mut updated = instance.clone();
            updated.tools = tools;
            self.kernel
                .runtime
                .applied_openapi_configs
                .write()
                .await
                .insert(instance_id, instance.effective_config.clone());
            self.kernel
                .control
                .registry
                .register_instance(updated)
                .await;
            self.mark_instance_applied(instance_id).await?;
            self.kernel
                .runtime
                .local_connections
                .write()
                .await
                .insert(instance_id);
            let tools = self
                .kernel
                .control
                .registry
                .list_instance_tools(instance_id)
                .await;
            self.upsert_instance_tools_projection(instance_id, &tools)
                .await?;

            // route.toml tool/policy entries skip never-connected instances at
            // boot ("no synced tools yet"), which made override persistence
            // require a manual /config/reload after every restart. Tools are
            // synced now — replay the scopes config so file-declared overrides
            // land. Idempotent (set_* upserts + journal reconciliation); the
            // gateway's boot connect runs through this same path, so its private
            // KV is seeded too. Never fail the connect over a reload hiccup.
            if let Err(error) = self.load_route_config().await {
                tracing::warn!("route.toml replay after connect failed: {error}");
            }
            self.kernel
                .execution
                .event_bus
                .publish(
                    Event::new(
                        "SERVICE_CONNECTED",
                        serde_json::json!({
                            "instance_id": instance_id,
                            "service_name": instance.service_name,
                            "scope": instance.scope,
                            "tools_count": tool_count,
                            "transport": "openapi"
                        }),
                    ),
                    true,
                )
                .await;
            return Ok(());
        }
        // Coalesce concurrent connects of the same instance (parallel gateway
        // mount builds, panel retries, OAuth callbacks): losers wait here,
        // then take the connected fast-path below instead of removing and
        // rebuilding the winner's just-created pool entry.
        //
        // Storm control: the hard timeout bounds the WHOLE attempt — window
        // queue, gate-held span (OAuth discovery, transport connect, startup
        // probe, tool sync) — so a batch boot always drains to terminal
        // states. The cleanup after a timeout is bounded too: the failure
        // paths below park forever when a quit streamable-http worker swallows
        // the disconnect ack (live wedge: linear stayed `starting` for hours
        // because `record_failure` never ran after `connect failed`).
        // Where the dropped attempt records what it installed. The timeout
        // drops the future, so the cleanup outside cannot ask it — but the
        // slot survives the drop, and the attempt writes its generation
        // right after `pool.add`, before anything can connect through it.
        // The timeout cleanup then tears down exactly that generation via
        // `disconnect_if_current` instead of disconnecting by instance id,
        // which could kill a newer attempt's already-installed generation.
        let installed_generation =
            std::sync::Arc::new(std::sync::OnceLock::<
                Arc<tokio::sync::Mutex<McpConnection>>,
            >::new());
        let result = tokio::time::timeout(
            crate::transport::client::ConnectionPool::connect_hard_timeout(),
            async {
                tracing::info!(%instance_id, "[CONNECT] queued for the connect window");
                // Underscore binding: unnamed drops immediately, plain name
                // warns — this one must live until the block ends.
                let _permit = self
                    .kernel
                    .execution
                    .pool
                    .connect_window()
                    .acquire_owned()
                    .await
                    .map_err(|_| {
                        Error::new(FailureCode::Internal, "connection pool is shut down")
                    })?;
                tracing::info!(%instance_id, "[CONNECT] window permit acquired");
                self.connect_wired_instance(
                    instance_id,
                    instance,
                    automatic_retry,
                    &installed_generation,
                )
                .await
            },
        )
        .await;
        match result {
            Ok(inner) => inner,
            Err(_) => {
                let budget = crate::transport::client::ConnectionPool::connect_hard_timeout();
                tracing::error!(
                    %instance_id,
                    budget_secs = budget.as_secs(),
                    "[CONNECT] hard timeout: connect span exceeded the budget; recording terminal failure"
                );
                let error = Error::new(
                    FailureCode::ConnectionTimedOut,
                    format!(
                        "service instance connect hard timeout: {instance_id}, budget={}s",
                        budget.as_secs()
                    ),
                );
                let cleanup = tokio::time::timeout(budget, async {
                    // Waiter semantics: an empty slot means this attempt
                    // never got past the window or the gate — its timeout
                    // only ends its own wait, and whoever currently holds
                    // the connect lifecycle owns the terminal record.
                    let was_current = self
                        .disconnect_with_proof(instance_id, installed_generation.get().cloned())
                        .await;
                    if was_current {
                        if let Err(record_error) = self.record_failure(instance_id, &error).await {
                            // A rejected transition (e.g. desired stopped) must not
                            // mask the real cause: the caller still gets the timeout.
                            tracing::warn!(
                                %instance_id,
                                "[CONNECT] could not record hard-timeout failure: {record_error}"
                            );
                        }
                    }
                })
                .await;
                if cleanup.is_err() {
                    tracing::error!(
                        %instance_id,
                        "[CONNECT] hard-timeout cleanup itself exceeded the budget; terminal failure returned without state record"
                    );
                }
                Err(error)
            }
        }
    }

    /// Bounded generation-bound teardown returning the ownership proof.
    /// `true` = the generation was the pool's current entry when the
    /// disconnect began (it was disconnected, its disconnect errored, or
    /// the bounded window expired mid-disconnect — all three passed the
    /// ptr_eq check before any await). `false` = already swapped out,
    /// nothing was touched, and the caller must not write failure state.
    async fn disconnect_with_proof(
        &self,
        instance_id: InstanceId,
        generation: Option<Arc<tokio::sync::Mutex<McpConnection>>>,
    ) -> bool {
        let Some(generation) = generation else {
            return false;
        };
        match tokio::time::timeout(
            FAILURE_CLEANUP_WINDOW,
            self.kernel
                .execution
                .pool
                .disconnect_if_current(instance_id, &generation),
        )
        .await
        {
            Ok(Ok(true)) | Ok(Err(_)) | Err(_) => true,
            Ok(Ok(false)) => false,
        }
    }

    /// The gate-held connect span for a wired (non-OpenAPI) instance:
    /// same-instance coalescing, state transitions, transport connect,
    /// startup probe, tool sync. Caller holds a connect-window permit.
    async fn connect_wired_instance(
        &self,
        instance_id: InstanceId,
        instance: crate::registry::ServiceInstance,
        automatic_retry: bool,
        installed_generation: &std::sync::OnceLock<Arc<tokio::sync::Mutex<McpConnection>>>,
    ) -> Result<()> {
        let connect_gate = self.kernel.execution.pool.connect_guard(instance_id).await;
        let _connect_gate = connect_gate.lock().await;
        let service_state = self
            .kernel
            .control
            .state
            .get(instance_id)
            .await?
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
        let now = Self::now_timestamp_f64();
        if self.kernel.execution.pool.is_connected(instance_id).await {
            if service_state.phase != RuntimePhase::Running {
                self.kernel
                    .control
                    .state
                    .dispatch(
                        instance_id,
                        ServiceStateEvent::TransportConnected,
                        Self::now_timestamp(),
                    )
                    .await?;
            }
            return Ok(());
        }
        if automatic_retry {
            if Self::retry_exhausted(&service_state, now) {
                return Err(Error::new(
                    FailureCode::Internal,
                    format!("Service instance automatic retry exhausted: {instance_id}"),
                ));
            }
            if let Some(retry_in_secs) = Self::retry_wait_seconds(&service_state, now) {
                return Err(Error::new(FailureCode::Internal, format!(
                    "Service instance reconnect backoff active: {instance_id}, retry_in={retry_in_secs}s"
                )));
            }
        }
        if automatic_retry {
            match service_state.recovery {
                RecoveryState::Waiting { attempt, .. } => {
                    self.kernel
                        .control
                        .state
                        .dispatch(
                            instance_id,
                            ServiceStateEvent::RecoveryProbeStarted { attempt },
                            Self::now_timestamp(),
                        )
                        .await?;
                }
                RecoveryState::Idle
                    if service_state.desired == crate::state::DesiredState::Stopped =>
                {
                    self.kernel
                        .control
                        .state
                        .dispatch(
                            instance_id,
                            ServiceStateEvent::StartRequested,
                            Self::now_timestamp(),
                        )
                        .await?;
                }
                RecoveryState::Idle | RecoveryState::Probing { .. } => {}
                RecoveryState::Exhausted { .. } => {
                    unreachable!("exhausted recovery rejected above")
                }
            }
        } else {
            self.kernel
                .control
                .state
                .dispatch(
                    instance_id,
                    ServiceStateEvent::StartRequested,
                    Self::now_timestamp(),
                )
                .await?;
        }

        let probe_runner = std::sync::Arc::new(self.kernel.execution.pool.clone());
        let ping_timeout_secs = self
            .kernel
            .runtime
            .runtime_config
            .ping_timeout_for_transport(instance.transport.as_str());
        if let Some(supervisor) = self.kernel.execution.supervisor.get() {
            supervisor.reset(instance_id).await;
            supervisor.register(instance_id).await;
            supervisor
                .start_health_worker(
                    probe_runner.clone(),
                    instance_id,
                    std::time::Duration::from_secs_f64(
                        self.kernel.runtime.runtime_config.liveness_interval_secs,
                    ),
                    std::time::Duration::from_secs_f64(ping_timeout_secs),
                )
                .await;
        }
        self.kernel
            .execution
            .event_bus
            .publish(
                Event::new(
                    "SERVICE_CONNECTION_REQUESTED",
                    serde_json::json!({
                        "instance_id": instance_id,
                        "service_name": instance.service_name,
                        "scope": instance.scope,
                    }),
                ),
                true,
            )
            .await;

        // Auth detection rides the real handshake: a 401 with a Bearer
        // challenge surfaces as ConnectionAuthRequired from the connect error
        // below (classified in `handshake_error`), and the challenge itself is
        // remembered by the auth coordinator for metadata discovery. The
        // standalone POST {} preflight probe was removed — endpoints are free
        // to reject the empty body as malformed, and the probe's answer can
        // diverge from what the handshake actually sees.
        let instance = self
            .kernel
            .control
            .registry
            .find_instance(instance_id)
            .await
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;

        let connect_timeout = std::time::Duration::from_secs(
            self.kernel
                .runtime
                .runtime_config
                .connect_timeout_for_transport(instance.transport.as_str())
                .try_into()
                .unwrap_or(1),
        );
        let mut transport_config: ServerConfig = match serde_json::from_value(
            serde_json::Value::Object(instance.effective_config.clone()),
        ) {
            Ok(config) => config,
            Err(error) => {
                let error = Error::new(
                    FailureCode::Internal,
                    format!(
                        "Effective config for instance {instance_id} cannot be decoded: {error}"
                    ),
                );
                // This attempt holds the connect gate but has installed no
                // generation yet: whatever sits in the pool belongs to
                // another owner, and disconnecting it by instance id would
                // tear down that generation. Recovery rebuilds on retry.
                self.record_failure(instance_id, &error).await?;
                return Err(error);
            }
        };
        // effective_config strips _mcpstore, but the transport needs the
        // definition-level handshake_mode to pick the right lifecycle mode.
        if let Some(definition) = self
            .kernel
            .control
            .registry
            .find_definition(&instance.service_name)
            .await
        {
            if let Some(mode) = definition.handshake_mode {
                let extension = transport_config
                    .mcpstore
                    .get_or_insert_with(Default::default);
                extension.handshake_mode = Some(mode);
            }
        }
        self.kernel.execution.pool.remove(instance_id).await.ok();
        // This attempt's connection generation. `add` returns the installed
        // Arc, so the credential can never be a successor swapped in behind
        // a readback. The startup probe below holds the connect gate for
        // its whole loop; carrying the generation lets it detect that a
        // newer attempt (or a cleanup) replaced the entry, and bail out
        // instead of keeping the gate hostage.
        let startup_generation = self
            .kernel
            .execution
            .pool
            .add(instance_id, &instance.service_name, transport_config)
            .await;
        // Publish the generation for the hard-timeout cleanup (see the slot
        // comment in the caller). Written before the first connect await so
        // a dropped attempt can never leave an installed generation
        // unreferenced.
        let _ = installed_generation.set(Arc::clone(&startup_generation));
        let connect_result: Result<()> = match tokio::time::timeout(
            connect_timeout,
            self.kernel.execution.pool.connect(instance_id),
        )
        .await
        {
            Ok(result) => result.map_err(Into::into),
            Err(_) => Err(Error::new(
                FailureCode::ConnectionTimedOut,
                format!(
                    "connection to service {} timed out after {}s",
                    instance.service_name,
                    connect_timeout.as_secs()
                ),
            )),
        };
        if let Err(error) = connect_result {
            // Bounded teardown first, ownership proof from its result: the
            // ptr_eq inside `disconnect_if_current` is the credential check,
            // so a swap during the await makes this a stale cleanup and the
            // successor owns failure accounting. A stalled disconnect still
            // counts as current — the check passed before the await.
            let was_current = self
                .disconnect_with_proof(instance_id, Some(Arc::clone(&startup_generation)))
                .await;
            if was_current {
                self.record_failure(instance_id, &error).await?;
            }
            return Err(error);
        }
        self.kernel
            .control
            .state
            .dispatch(
                instance_id,
                ServiceStateEvent::TransportConnected,
                Self::now_timestamp(),
            )
            .await?;

        // Run startup probe before declaring the service connected. For OpenAPI virtual
        // instances this is skipped; availability is determined by HTTP requests.
        if !self.is_openapi_virtual_instance(instance_id).await? {
            if let Some(supervisor) = self.kernel.execution.supervisor.get() {
                match supervisor
                    .run_startup_probe(probe_runner, instance_id, Some(Arc::clone(&startup_generation)))
                    .await
                {
                    super::super::health::supervisor::StartupOutcome::Healthy => {}
                    super::super::health::supervisor::StartupOutcome::TimedOut => {
                        tracing::warn!(
                            %instance_id,
                            "startup probe timed out; failing service connect"
                        );
                        let error = Error::new(
                            FailureCode::ProbeTimedOut,
                            format!("service instance startup probe timed out: {instance_id}"),
                        );
                        self.record_failure(instance_id, &error).await?;
                        return Err(error);
                    }
                    super::super::health::supervisor::StartupOutcome::Superseded => {
                        // The pool no longer maps this attempt's generation:
                        // the entry was removed or swapped to a newer
                        // attempt's generation, and that owner now holds
                        // failure accounting for the instance. Fail this
                        // attempt without recording a service failure —
                        // recording one here would mislabel another
                        // generation's state.
                        tracing::warn!(
                            %instance_id,
                            "startup probe superseded by a newer connection attempt"
                        );
                        return Err(Error::new(
                            FailureCode::ConnectionClosed,
                            format!(
                                "connect attempt for service instance {instance_id} was superseded by a newer attempt"
                            ),
                        ));
                    }
                }
            }
        }

        self.kernel
            .control
            .state
            .dispatch(
                instance_id,
                ServiceStateEvent::HealthObserved {
                    health: HealthState::Healthy,
                    metrics: HealthMetrics::default(),
                    failure: None,
                },
                Self::now_timestamp(),
            )
            .await?;
        self.kernel
            .control
            .state
            .dispatch(
                instance_id,
                ServiceStateEvent::ToolSyncStarted,
                Self::now_timestamp(),
            )
            .await?;

        let tool_discovery = match self
            .kernel
            .execution
            .pool
            .server_metadata(instance_id)
            .await
        {
            Ok(Some(metadata)) if metadata.capabilities.tools => {
                self.kernel.execution.pool.list_tools(instance_id).await
            }
            Ok(Some(_)) => Ok(Vec::new()),
            Ok(None) => Err(crate::error::Error::new(
                crate::error::FailureCode::NotConnected,
                instance_id.to_string(),
            )),
            Err(error) => Err(error),
        };
        let tools = match tool_discovery {
            Ok(tools) => tools,
            Err(error) => {
                // Same generation credential as the connect-failure path
                // above: bounded teardown, and failure accounting only
                // under the ownership proof it returns.
                let was_current = self
                    .disconnect_with_proof(instance_id, Some(Arc::clone(&startup_generation)))
                    .await;
                if was_current {
                    self.record_failure(instance_id, &error).await?;
                }
                return Err(error);
            }
        };
        let tool_infos: Vec<crate::registry::ToolInfo> =
            tools.into_iter().map(Into::into).collect();
        let tool_count = tool_infos.len();
        self.kernel
            .control
            .state
            .dispatch(
                instance_id,
                ServiceStateEvent::ToolSyncSucceeded {
                    tools: tool_infos.iter().map(|tool| tool.name.clone()).collect(),
                },
                Self::now_timestamp(),
            )
            .await?;

        let mut updated = instance.clone();
        updated.tools = tool_infos;
        self.kernel
            .control
            .registry
            .register_instance(updated)
            .await;
        self.mark_instance_applied(instance_id).await?;
        self.kernel
            .runtime
            .local_connections
            .write()
            .await
            .insert(instance_id);

        let tools = self
            .kernel
            .control
            .registry
            .list_instance_tools(instance_id)
            .await;
        self.upsert_instance_tools_projection(instance_id, &tools)
            .await?;

        // route.toml tool/policy entries skip never-connected instances at
        // boot ("no synced tools yet"), which made override persistence
        // require a manual /config/reload after every restart. Tools are
        // synced now — replay the scopes config so file-declared overrides
        // land. Idempotent (set_* upserts + journal reconciliation); the
        // gateway's boot connect runs through this same path, so its private
        // KV is seeded too. Never fail the connect over a reload hiccup.
        if let Err(error) = self.load_route_config().await {
            tracing::warn!("route.toml replay after connect failed: {error}");
        }

        self.kernel
            .execution
            .event_bus
            .publish(
                Event::new(
                    "SERVICE_CONNECTED",
                    serde_json::json!({
                        "instance_id": instance_id,
                        "service_name": instance.service_name,
                        "scope": instance.scope,
                        "tools_count": tool_count
                    }),
                ),
                true,
            )
            .await;

        tracing::info!(
            "[STORE] Service instance connected: {} (service={}, tools={})",
            instance_id,
            instance.service_name,
            tool_count
        );
        Ok(())
    }
}
