use crate::state::{FailurePhase, HealthMetrics, HealthState, RecoveryState, RuntimePhase, ServiceStateEvent};
use crate::store::prelude::*;

use std::sync::Arc;

/// Per-attempt slot shared between the connect span and the hard-timeout
/// handler: the attempt number claimed under the same-instance gate, plus
/// the lifecycle phase the span is currently inside. The phase a timeout
/// reports is the one the span was cancelled in — recorded right before
/// each long await — never a guess derived from the caller's flags.
///
/// The slot also carries what survives the span's death: the disposal
/// receipts of every real spawn it made (so the timeout's return boundary
/// can still wait out the launches it cancelled), and the pre-commit
/// snapshot (so a commit the span never got to unwind restores its own
/// writes).
#[derive(Debug, Default)]
pub(crate) struct ConnectAttemptSlot {
    number: std::sync::atomic::AtomicU64,
    phase: std::sync::atomic::AtomicU8,
    launches: crate::transport::LaunchReceipts,
    restore: std::sync::Mutex<Option<InstanceRestorePoint>>,
}

/// What a cancelled or failed commit puts back: the instance as it was
/// before the commit re-registered it, tools included.
#[derive(Debug)]
struct InstanceRestorePoint {
    instance: crate::registry::ServiceInstance,
}

impl ConnectAttemptSlot {
    /// The attempt number this span claimed (0 = queued, never ran).
    pub(crate) fn claimed(&self) -> u64 {
        self.number.load(std::sync::atomic::Ordering::Acquire)
    }

    fn claim(&self, number: u64) {
        self.number
            .store(number, std::sync::atomic::Ordering::Release);
    }

    fn set_phase(&self, phase: FailurePhase) {
        self.phase
            .store(phase as u8, std::sync::atomic::Ordering::Release);
    }

    fn current_phase(&self) -> FailurePhase {
        match self.phase.load(std::sync::atomic::Ordering::Acquire) {
            0 => FailurePhase::Start,
            1 => FailurePhase::Transport,
            2 => FailurePhase::Health,
            3 => FailurePhase::Recovery,
            4 => FailurePhase::Auth,
            _ => FailurePhase::Tools,
        }
    }

    fn launch_receipts(&self) -> &crate::transport::LaunchReceipts {
        &self.launches
    }

    /// Snapshot taken just before the commit block rewrites the registry.
    fn store_restore(&self, instance: crate::registry::ServiceInstance) {
        *self
            .restore
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(InstanceRestorePoint { instance });
    }

    fn take_restore(&self) -> Option<InstanceRestorePoint> {
        self.restore
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    #[cfg(test)]
    pub(crate) fn for_test(number: u64, phase: FailurePhase) -> Self {
        let slot = Self::default();
        slot.number
            .store(number, std::sync::atomic::Ordering::Release);
        slot.phase.store(phase as u8, std::sync::atomic::Ordering::Release);
        slot
    }
}

/// Test-only hold (milliseconds) between the restart announcement and the
/// pool entry rebuild; the natural-exit barrier regression parks the connect
/// span here so its hard budget fires at that exact window.
#[cfg(test)]
pub(crate) static PRE_REBUILD_DELAY_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Test-only hold (milliseconds) inside the tools span, after the sync
/// announcement: the slow-write regressions park the span here so the hard
/// budget fires in the Tools phase despite the lib-test protocol timeout.
#[cfg(test)]
pub(crate) static PRE_TOOLS_DELAY_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// One hard-timeout failure-record write gets this long before the record is
/// treated as "state writes unavailable" and queued for replay.
const RECORD_TRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

/// Total window a hard-timeout failure record may replay for before giving
/// up: long enough to outlive a KV hiccup, short enough that a permanent
/// outage surfaces in logs instead of lurking forever.
const RECORD_REPLAY_WINDOW: std::time::Duration = std::time::Duration::from_secs(8);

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
            // Same one-transaction rule as the wired path: a failed apply or
            // projection write rolls the registry back to the pre-update
            // snapshot, drops the local ownership entry and the applied-config
            // marker, and records the failure in the Tools phase.
            let committed = async {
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
                Ok(())
            }
            .await;
            if let Err(error) = committed {
                tracing::warn!("committing OpenAPI instance {instance_id} failed; rolling back the half-built connection: {error}");
                self.kernel
                    .control
                    .registry
                    .register_instance(instance.clone())
                    .await;
                self.kernel
                    .runtime
                    .local_connections
                    .write()
                    .await
                    .remove(&instance_id);
                self.kernel
                    .runtime
                    .applied_openapi_configs
                    .write()
                    .await
                    .remove(&instance_id);
                self.kernel.execution.pool.remove(instance_id).await.ok();
                self.record_failure_in_phase(instance_id, &error, FailurePhase::Tools)
                    .await?;
                return Err(error);
            }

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
        let hard_budget = std::time::Duration::from_secs(
            self.kernel
                .runtime
                .runtime_config
                .connect_hard_timeout_secs
                .max(1) as u64,
        );
        // The attempt slot pairs the timeout cleanup with the span it belongs
        // to: 0 while the span is still queued on the same-instance gate,
        // claimed once the span actually runs. A timeout that fires while the
        // slot is 0 ends a queued waiter only; a claimed slot tells the
        // cleanup which attempt number it may still act for, and the phase
        // field tells it where that attempt was cancelled.
        let attempt = Arc::new(ConnectAttemptSlot::default());
        let result = tokio::time::timeout(
            hard_budget,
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
                self.connect_wired_instance(instance_id, instance, automatic_retry, &attempt)
                    .await
            },
        )
        .await;
        match result {
            Ok(inner) => inner,
            Err(_) => {
                tracing::error!(
                    %instance_id,
                    budget_secs = hard_budget.as_secs(),
                    "[CONNECT] hard timeout: connect span exceeded the budget; recording terminal failure"
                );
                let error = Error::new(
                    FailureCode::ConnectionTimedOut,
                    format!(
                        "service instance connect hard timeout: {instance_id}, budget={}s",
                        hard_budget.as_secs()
                    ),
                );
                self.record_connect_budget_failure(
                    instance_id,
                    &error,
                    hard_budget,
                    Arc::clone(&attempt),
                )
                .await;
                Err(error)
            }
        }
    }

    /// Terminal bookkeeping for a connect attempt whose hard budget elapsed,
    /// bounded by `budget` end to end. The caller still returns the timeout
    /// error regardless of what this achieves.
    ///
    /// The failure record travels with its own windows, independent of the
    /// cleanup budget: one write attempt is given [`RECORD_TRY_WINDOW`], and
    /// an unavailable write replays until [`RECORD_REPLAY_WINDOW`] elapses.
    ///
    /// Attempt attribution: only the span that actually ran (claimed its
    /// attempt number under the same-instance gate) may write terminal state,
    /// and only while no newer attempt has taken over the instance — a
    /// queued-only timeout just ends the waiter, and a superseded attempt
    /// leaves the state its successor owns. The exemption for a committed
    /// attempt additionally requires a LIVE transport: a stale commit stamp
    /// over a naturally-exited connection is not a running service, and
    /// sparing it would strand the instance in Starting behind a dead entry.
    /// Anything uncommitted or dead is torn down, its launches settle their
    /// disposal receipts, and the failure is recorded — the record travels
    /// on its own task so a stalled state write can neither eat the cleanup
    /// budget nor be dropped by it.
    pub(crate) async fn record_connect_budget_failure(
        &self,
        instance_id: InstanceId,
        error: &Error,
        budget: std::time::Duration,
        attempt: Arc<ConnectAttemptSlot>,
    ) {
        let claimed = attempt.claimed();
        if claimed == 0 {
            tracing::info!(
                %instance_id,
                "[CONNECT] hard timeout ended a queued attempt that never ran; nothing to record or clean up"
            );
            return;
        }
        // The phase the span was cancelled in: whichever await it was parked
        // on when the budget elapsed updated the slot before parking.
        let phase = attempt.current_phase();
        let cleanup_deadline = std::time::Instant::now() + budget;
        let cleanup = tokio::time::timeout(budget, async {
            let gate = self.kernel.execution.pool.connect_guard(instance_id).await;
            let _gate = gate.lock().await;
            if self.kernel.execution.pool.connect_attempt(instance_id) != claimed {
                tracing::info!(
                    %instance_id,
                    "[CONNECT] hard timeout's attempt was superseded; leaving the state to the current attempt"
                );
                return;
            }
            // Exemption needs BOTH facts of a fully-started connection: the
            // current generation's commit stamp AND a transport that is
            // still alive. The pool's own fast-reuse check uses the same
            // pair; a cleanup that only trusted the stamp spared a dead
            // entry behind a naturally-exited transport.
            let committed = self.connect_instance_committed(instance_id).await;
            let live = self.kernel.execution.pool.is_connected(instance_id).await;
            if committed && live {
                tracing::info!(
                    %instance_id,
                    "[CONNECT] hard timeout was the waiter's budget; a coalesced attempt completed this instance — leaving it running"
                );
                return;
            }
            // Terminal failure. Accounting leaves FIRST, on its own task: a
            // state write stalled behind a slow KV must not delay (or be
            // dropped with) the teardown, and must not hold the instance's
            // state lock while it waits. Each replay re-checks the attempt
            // number and the stop desire, and the state machine's versioned
            // conditional write arbitrates the final landing — a record
            // replayed after a successor claimed the instance skips, and a
            // CAS lost to an interleaved write re-reads before deciding.
            let store = self.kernel.runtime.self_weak.get().and_then(std::sync::Weak::upgrade);
            if let Some(store) = store {
                // Rebuilt rather than cloned: the boundary's error is always
                // the plain ConnectionTimedOut envelope, and `Error` carries
                // no Clone. Code + message are all the record needs.
                let error = Error::new(error.code(), error.to_string());
                tokio::spawn(async move {
                    let replay_deadline = std::time::Instant::now() + RECORD_REPLAY_WINDOW;
                    loop {
                        if store.kernel.execution.pool.connect_attempt(instance_id) != claimed {
                            tracing::info!(
                                %instance_id,
                                "[CONNECT] late hard-timeout record skipped: a newer attempt owns the instance"
                            );
                            return;
                        }
                        // A stop requested while the record waited must not
                        // be answered with a failure verdict of its own.
                        match store.kernel.control.state.get(instance_id).await {
                            Ok(Some(state))
                                if state.desired != crate::state::DesiredState::Running =>
                            {
                                tracing::info!(
                                    %instance_id,
                                    "[CONNECT] late hard-timeout record skipped: the instance was stopped while the record waited"
                                );
                                return;
                            }
                            Ok(Some(_)) | Ok(None) => {}
                            Err(_) => {}
                        }
                        let recorded = tokio::time::timeout(
                            RECORD_TRY_WINDOW,
                            store.record_failure_in_phase(instance_id, &error, phase),
                        )
                        .await;
                        let landed = match recorded {
                            Ok(Ok(())) => true,
                            Ok(Err(record_error)) => {
                                tracing::warn!(
                                    %instance_id,
                                    "[CONNECT] hard-timeout failure record rejected, replaying: {record_error}"
                                );
                                false
                            }
                            Err(_) => {
                                tracing::warn!(
                                    %instance_id,
                                    "[CONNECT] hard-timeout failure record unavailable, replaying once state writes recover"
                                );
                                false
                            }
                        };
                        if landed {
                            return;
                        }
                        if std::time::Instant::now() >= replay_deadline {
                            tracing::error!(
                                %instance_id,
                                "[CONNECT] hard-timeout failure record never landed within the replay window"
                            );
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                });
            } else {
                tracing::warn!(
                    %instance_id,
                    "[CONNECT] store handle gone before the hard-timeout failure could be recorded"
                );
            }
            // Teardown and receipt settlement run together under one absolute
            // deadline: pool.remove hands the entry's termination to its
            // launch owner (the monitor), and the receipts report when the
            // kill, the reap and the handle release have landed — including
            // for a spawn whose handshake was cancelled before it ever
            // produced a StdioProcess. A missing receipt is logged, never
            // assumed.
            let removal = self.kernel.execution.pool.remove(instance_id);
            let settlement = attempt.launch_receipts().settle_all(cleanup_deadline);
            let (removal_result, outcomes) = tokio::join!(removal, settlement);
            if let Err(remove_error) = removal_result {
                tracing::error!(
                    %instance_id,
                    "[CONNECT] hard-timeout teardown failed: {remove_error}"
                );
            }
            for (launch, outcome) in outcomes {
                if let crate::transport::LaunchOutcome::Failed(detail) = outcome {
                    tracing::error!(
                        %instance_id,
                        attempt = claimed,
                        launch,
                        %detail,
                        "[CONNECT] launch disposal failed at the hard-timeout boundary"
                    );
                }
            }
            // A commit block the span never got to unwind (cancel mid-write)
            // never reached its own error branch: restore its registry,
            // ownership and readable projections here, from the snapshot it
            // stored before touching anything.
            if let Some(restore) = attempt.take_restore() {
                tracing::warn!(
                    %instance_id,
                    "[CONNECT] restoring registry and projections for a commit cancelled by the hard budget"
                );
                self.kernel
                    .control
                    .registry
                    .register_instance(restore.instance)
                    .await;
                self.kernel
                    .runtime
                    .local_connections
                    .write()
                    .await
                    .remove(&instance_id);
                let tools = self
                    .kernel
                    .control
                    .registry
                    .list_instance_tools(instance_id)
                    .await;
                if let Err(restore_error) = self
                    .restore_instance_tools_projection(instance_id, &tools)
                    .await
                {
                    tracing::error!(
                        %instance_id,
                        "[CONNECT] hard-timeout projection restore failed: {restore_error}"
                    );
                }
                if let Err(restore_error) = self.upsert_instance_projection(instance_id).await {
                    tracing::error!(
                        %instance_id,
                        "[CONNECT] hard-timeout applied-entity restore failed: {restore_error}"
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
    }

    /// True when the pool entry is a fully-started connection: the commit
    /// stamp for the CURRENT connection epoch is set — meaning transport up
    /// AND every registry/projection/ownership write finished. A refresh's
    /// Syncing churn cannot clear it, and a half-built entry whose span was
    /// cancelled between the handshake and the commit point never has it.
    async fn connect_instance_committed(&self, instance_id: InstanceId) -> bool {
        self.kernel
            .execution
            .pool
            .connection_committed(instance_id)
    }

    /// Tear down a half-built connection and record the failure in `phase`,
    /// keeping `error` as the attempt's result: the pool entry (and its
    /// launches, through the disconnect) is disposed, and a failed record is
    /// logged, never allowed to replace the original cause.
    async fn abandon_partial_connection(
        &self,
        instance_id: InstanceId,
        error: Error,
        phase: FailurePhase,
    ) -> Error {
        self.kernel.execution.pool.remove(instance_id).await.ok();
        if let Err(record_error) = self
            .record_failure_in_phase(instance_id, &error, phase)
            .await
        {
            // A rejected transition (e.g. desired stopped) must not mask
            // the real cause: the caller still gets the original error.
            tracing::warn!(
                %instance_id,
                "[CONNECT] could not record the failure of a half-built connect: {record_error}"
            );
        }
        error
    }

    /// The gate-held connect span for a wired (non-OpenAPI) instance:
    /// same-instance coalescing, state transitions, transport connect,
    /// startup probe, tool sync. Caller holds a connect-window permit.
    /// `attempt` is the caller's attempt slot: claimed (under the gate) once
    /// this span becomes the instance's current attempt, and stamped with
    /// the lifecycle phase before each long await so a hard timeout reports
    /// the phase it actually cancelled.
    async fn connect_wired_instance(
        &self,
        instance_id: InstanceId,
        instance: crate::registry::ServiceInstance,
        automatic_retry: bool,
        attempt: &ConnectAttemptSlot,
    ) -> Result<()> {
        let connect_gate = self.kernel.execution.pool.connect_guard(instance_id).await;
        let _connect_gate = connect_gate.lock().await;
        // This span now owns the instance's connect state: later timeout
        // cleanups compare against this number.
        attempt.claim(self.kernel.execution.pool.claim_connect_attempt(instance_id));
        let lifecycle_phase = if automatic_retry {
            crate::state::FailurePhase::Recovery
        } else {
            crate::state::FailurePhase::Start
        };
        attempt.set_phase(lifecycle_phase);
        let service_state = self
            .kernel
            .control
            .state
            .get(instance_id)
            .await?
            .ok_or_else(|| Error::new(FailureCode::ServiceNotFound, instance_id.to_string()))?;
        let now = Self::now_timestamp_f64();
        // Fast reuse is only for a fully-started connection. A half-built
        // entry (transport up, tool sync still pending or failed — e.g. the
        // previous span was cancelled by the hard budget mid-sync) is torn
        // down and rebuilt by the full span below, never reported as a
        // connected service. The committed fact is the pool's epoch stamp,
        // so a concurrent refresh's Syncing churn cannot disqualify it.
        if self.kernel.execution.pool.is_connected(instance_id).await
            && self.connect_instance_committed(instance_id).await
        {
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
            // Heal a tools.status a concurrent refresh left in Syncing: the
            // connection is committed, so the tools are already in the
            // registry — re-assert them instead of rebuilding the connection.
            if service_state.tools.status != crate::state::ToolsStatus::Ready {
                let synced = self
                    .kernel
                    .control
                    .registry
                    .list_instance_tools(instance_id)
                    .await;
                if let Err(error) = self
                    .kernel
                    .control
                    .state
                    .dispatch(
                        instance_id,
                        ServiceStateEvent::ToolSyncSucceeded {
                            tools: synced.iter().map(|tool| tool.name.clone()).collect(),
                        },
                        Self::now_timestamp(),
                    )
                    .await
                {
                    tracing::warn!(
                        %instance_id,
                        %error,
                        "committed connection reused with a stale tools status; re-assert failed"
                    );
                }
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
                return Err(self
                    .abandon_partial_connection(instance_id, error, lifecycle_phase)
                    .await);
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
        // Test-only hold in the window between the (re)start announcement and
        // the entry rebuild — the exact cancellation point of the
        // natural-exit barrier regression, where the old entry is still
        // present, dead, and carrying its stale commit stamp.
        #[cfg(test)]
        {
            let hold_ms = PRE_REBUILD_DELAY_MS.load(std::sync::atomic::Ordering::Acquire);
            if hold_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
            }
        }
        self.kernel.execution.pool.remove(instance_id).await.ok();
        self.kernel
            .execution
            .pool
            .add(instance_id, &instance.service_name, transport_config)
            .await;
        attempt.set_phase(FailurePhase::Transport);
        let connect_result: Result<()> = match tokio::time::timeout(
            connect_timeout,
            self.kernel
                .execution
                .pool
                .connect(instance_id, attempt.launch_receipts()),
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
            return Err(self
                .abandon_partial_connection(instance_id, error, attempt.current_phase())
                .await);
        }
        if let Err(error) = self
            .kernel
            .control
            .state
            .dispatch(
                instance_id,
                ServiceStateEvent::TransportConnected,
                Self::now_timestamp(),
            )
            .await
        {
            return Err(self
                .abandon_partial_connection(instance_id, error.into(), attempt.current_phase())
                .await);
        }

        // Run startup probe before declaring the service connected. For OpenAPI virtual
        // instances this is skipped; availability is determined by HTTP requests.
        if !self.is_openapi_virtual_instance(instance_id).await? {
            if let Some(supervisor) = self.kernel.execution.supervisor.get() {
                attempt.set_phase(FailurePhase::Health);
                match supervisor
                    .run_startup_probe(probe_runner, instance_id)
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
                        return Err(self
                            .abandon_partial_connection(instance_id, error, FailurePhase::Health)
                            .await);
                    }
                }
            }
        }

        if let Err(error) = self
            .kernel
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
            .await
        {
            return Err(self
                .abandon_partial_connection(instance_id, error.into(), attempt.current_phase())
                .await);
        }
        // The attempt's phase must be Tools BEFORE the first awaitable
        // operation of the tools span (the sync announcement dispatch). A hard
        // timeout that fires inside that dispatch — or a stalled subscriber
        // eating the publish wait — must still settle the failure in the
        // phase the attempt was actually in, not the stale earlier phase.
        attempt.set_phase(FailurePhase::Tools);
        if let Err(error) = self
            .kernel
            .control
            .state
            .dispatch(
                instance_id,
                ServiceStateEvent::ToolSyncStarted,
                Self::now_timestamp(),
            )
            .await
        {
            // A direct dispatch error here used to return through `?` and
            // leak the live half-built entry with no failure record at all.
            return Err(self
                .abandon_partial_connection(instance_id, error.into(), attempt.current_phase())
                .await);
        }

        let tool_discovery = match self
            .kernel
            .execution
            .pool
            .server_metadata(instance_id)
            .await
        {
            Ok(Some(metadata)) if metadata.capabilities.tools => {
                // Test-only hold inside the tools span: the hard-budget Tools
                // regressions park the span here — past the lib-test protocol
                // request timeout, inside the phase the budget must report.
                #[cfg(test)]
                {
                    let hold_ms = PRE_TOOLS_DELAY_MS.load(std::sync::atomic::Ordering::Acquire);
                    if hold_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
                    }
                }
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
                // A failed sync means the commit never happened: leave no
                // half-built entry (and no parked child) behind.
                return Err(self
                    .abandon_partial_connection(instance_id, error, FailurePhase::Tools)
                    .await);
            }
        };
        let tool_infos: Vec<crate::registry::ToolInfo> =
            tools.into_iter().map(Into::into).collect();
        let tool_names: Vec<String> = tool_infos.iter().map(|tool| tool.name.clone()).collect();
        let tool_count = tool_infos.len();

        // Commit sequence: registry, applied marker, local ownership and the
        // tools projection are written FIRST; the pool commit stamp only goes
        // down after they are durable; the Ready publication is LAST. This
        // ordering is what makes the commit stamp mean "everything a caller
        // needs is in place": publishing Ready (or stamping the epoch) before
        // the registry write advertised a fully-tooled service that did not
        // exist yet — a caller in that window saw zero tools and a hard
        // timeout's cleanup spared a hollow connection.
        let mut updated = instance.clone();
        updated.tools = tool_infos;
        // Snapshot BEFORE the commit block rewrites anything: a commit the
        // span never got to unwind (hard budget cancels it mid-write) is
        // restored by the timeout's cleanup from this point.
        attempt.store_restore(instance.clone());
        self.kernel
            .control
            .registry
            .register_instance(updated)
            .await;
        // The three durable writes below are one transaction. A failure in
        // any of them must not strand a half-built connection: the registry
        // is rolled back to the PRE-update snapshot, the readable tool
        // surface and the applied entity are rewritten from it, the local
        // ownership entry is removed, and the pool entry is dropped (it was
        // never stamped, so no fast path can reuse it). The attempt ends in
        // the Tools phase carrying the original error; a failed restore or
        // record is logged, never allowed to replace that error.
        let committed = async {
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
            Ok(())
        }
        .await;
        if let Err(error) = committed {
            tracing::warn!("committing {instance_id} failed; rolling back the half-built connection: {error}");
            self.kernel
                .control
                .registry
                .register_instance(instance.clone())
                .await;
            self.kernel
                .runtime
                .local_connections
                .write()
                .await
                .remove(&instance_id);
            // The failed attempt may have already written durable tool
            // entities, the relation and the applied entity; rewrite the
            // readable surface from the restored registry so no half
            // projection outlives the rollback.
            let previous_tools = self
                .kernel
                .control
                .registry
                .list_instance_tools(instance_id)
                .await;
            if let Err(restore_error) = self
                .restore_instance_tools_projection(instance_id, &previous_tools)
                .await
            {
                tracing::error!(
                    %instance_id,
                    "[CONNECT] commit rollback projection restore failed: {restore_error}"
                );
            }
            if let Err(restore_error) = self.upsert_instance_projection(instance_id).await {
                tracing::error!(
                    %instance_id,
                    "[CONNECT] commit rollback applied-entity restore failed: {restore_error}"
                );
            }
            return Err(self
                .abandon_partial_connection(instance_id, error, FailurePhase::Tools)
                .await);
        }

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
            .pool
            .mark_connection_committed(instance_id);
        self.kernel
            .control
            .state
            .dispatch(
                instance_id,
                ServiceStateEvent::ToolSyncSucceeded {
                    tools: tool_names,
                },
                Self::now_timestamp(),
            )
            .await?;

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
