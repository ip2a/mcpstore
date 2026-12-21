use crate::state::{
    FailureInfo, FailurePhase, HealthMetrics, HealthState, RecoveryState, RuntimePhase,
    ServiceStateEvent,
};
use crate::store::prelude::*;
use std::sync::Arc;

/// Bounds the failure-path teardown at every connect span exit. The
/// ownership proof must survive a wedged transport: the window expiring
/// mid-disconnect still counts as current (the ptr_eq check passed before
/// the await), so failure accounting is never swallowed by a stalled
/// cleanup.


use crate::store::RecordOutcome;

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
    /// The first failure the span decided to surface (code + message +
    /// phase), saved BEFORE the cancellable cleanup writes that carry it:
    /// a hard budget firing while the failure record's own state write is
    /// slow must not mask the real cause behind ConnectionTimedOut.
    first_error: std::sync::Mutex<Option<(FailureCode, String, FailurePhase)>>,
}

/// What a cancelled or failed commit puts back: the instance as it was
/// before the commit re-registered it, plus the tools-surface undo (pre-
/// write snapshot + what the write itself landed).
#[derive(Debug)]
struct InstanceRestorePoint {
    instance: crate::registry::ServiceInstance,
    tools: std::sync::Arc<crate::kv::ToolsProjectionUndo>,
    /// The attempt that captured this undo. The rollback is the owner of
    /// the instance's surface only while no newer attempt has claimed it;
    /// every restore write re-checks this, so a successor that claimed
    /// and committed while the rollback was parked keeps everything it
    /// wrote.
    attempt: u64,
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

    /// Snapshot taken just before the commit block rewrites anything: the
    /// registry as it was, plus the shared tools-surface undo the commit's
    /// writes record into.
    fn store_restore(
        &self,
        instance: crate::registry::ServiceInstance,
        tools: std::sync::Arc<crate::kv::ToolsProjectionUndo>,
        attempt: u64,
    ) {
        *self
            .restore
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(InstanceRestorePoint { instance, tools, attempt });
    }

    /// The commit landed: nothing left to undo — the boundary must never
    /// roll back a committed connection.
    fn clear_restore(&self) {
        *self
            .restore
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn take_restore(&self) -> Option<InstanceRestorePoint> {
        self.restore
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// Save the first failure the span decided to surface, before the
    /// cleanup writes that carry it. Idempotent per cause: only the FIRST
    /// save wins, so a cascade of secondary errors can never overwrite it.
    fn set_first_error(&self, error: &Error, phase: FailurePhase) {
        let mut slot = self
            .first_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some((error.code(), error.message().to_string(), phase));
        }
    }

    /// The saved first failure, if any: the real cause a hard-timeout
    /// boundary must preserve instead of masking with ConnectionTimedOut.
    fn first_error(&self) -> Option<(FailureCode, String, FailurePhase)> {
        self.first_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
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

/// Finalizes a connect attempt whose caller abandoned the whole connect
/// future (external cancel). The hard timeout has its own in-place
/// boundary; an abort has none — without this guard the span's half-built
/// launches and pool entry would outlive the attempt with nobody to
/// terminate them. Held OUTSIDE the budgeted span so the timeout's drop of
/// the span does not fire it; disarmed once the in-place bookkeeping has
/// completed. The spawned finalizer runs the same attempt adjudication as
/// the boundary — every step is idempotent, so an abort during the
/// boundary's own bookkeeping double-adjudicates safely.
struct SpanCancelGuard {
    store: std::sync::Weak<MCPStore>,
    instance_id: InstanceId,
    attempt: Arc<ConnectAttemptSlot>,
    budget: std::time::Duration,
    completed: std::sync::atomic::AtomicBool,
}

impl SpanCancelGuard {
    fn disarm(&mut self) {
        self.completed
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for SpanCancelGuard {
    fn drop(&mut self) {
        if self.completed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let Some(store) = self.store.upgrade() else {
            tracing::error!(
                instance_id = %self.instance_id,
                "[CONNECT] caller abandoned the connect after the runtime handle was dropped; the attempt cannot be finalized"
            );
            return;
        };
        let instance_id = self.instance_id;
        let attempt = Arc::clone(&self.attempt);
        let budget = self.budget;
        let error = Error::new(
            FailureCode::CallCancelled,
            format!("service instance connect cancelled before completion: {instance_id}"),
        );
        // The finalizer must not live on the abandoning caller's runtime:
        // the caller may drop it right after this Drop, and a spawned task
        // would die with it — the attempt would never be finalized. A
        // plain OS thread with its own single-thread runtime is the
        // carrier.
        let spawn = std::thread::Builder::new()
            .name(format!("connect-finalizer-{instance_id}"))
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    tracing::error!(
                        %instance_id,
                        "[CONNECT] abandoned connect could not start its finalizer runtime; the attempt cannot be finalized"
                    );
                    return;
                };
                runtime.block_on(async move {
                    tracing::warn!(
                        %instance_id,
                        "[CONNECT] caller abandoned the connect; the detached finalizer settles the attempt"
                    );
                    store
                        .record_connect_budget_failure(instance_id, &error, budget, attempt)
                        .await;
                });
            });
        if let Err(error) = spawn {
            tracing::error!(
                %instance_id,
                "[CONNECT] abandoned connect could not spawn its finalizer: {error}; the attempt cannot be finalized"
            );
        }
    }
}

/// Test-only holds that park a connect span at a chosen lane (between the
/// restart announcement and the pool entry rebuild; inside the tools span
/// after the sync announcement) so the hard-budget and natural-exit
/// regressions can fire the clock at that exact window. Scoped to one
/// store (its injection scope id) + instance: a concurrent test's connect
/// is never parked, and dropping a guard revokes ITS OWN registration —
/// two identical holds on one target outlive the first guard's release.
#[cfg(test)]
pub(crate) mod budget_holds {
    use std::sync::Mutex;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Lane {
        Rebuild,
        Tools,
        /// The window between the commit block's durable writes and the
        /// commit stamp: still fully undoable.
        PreStamp,
    }

    type Hold = (u64, Lane, u64, crate::identity::InstanceId, u64);

    static NEXT_REGISTRATION: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(1);
    static HOLDS: Mutex<Vec<Hold>> = Mutex::new(Vec::new());

    pub(crate) struct HoldGuard(u64);

    impl Drop for HoldGuard {
        fn drop(&mut self) {
            HOLDS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .retain(|(registration, ..)| registration != &self.0);
        }
    }

    pub(crate) fn hold(
        lane: Lane,
        scope: u64,
        instance_id: crate::identity::InstanceId,
        ms: u64,
    ) -> HoldGuard {
        let registration = NEXT_REGISTRATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        HOLDS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((registration, lane, scope, instance_id, ms));
        HoldGuard(registration)
    }

    pub(crate) fn hold_ms(
        lane: Lane,
        scope: u64,
        instance_id: crate::identity::InstanceId,
    ) -> u64 {
        HOLDS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|(_, held_lane, held_scope, held_id, _)| {
                *held_lane == lane && *held_scope == scope && *held_id == instance_id
            })
            .map(|(_, _, _, _, ms)| *ms)
            .unwrap_or(0)
    }
}

/// Total window a hard-timeout failure record may replay for before giving
/// up: long enough to outlive an extended KV outage (a persistently slow
/// store must not permanently swallow a terminal verdict — the record keeps
/// replaying until the store recovers), short enough that a permanent
/// outage surfaces in logs instead of lurking forever.
const RECORD_REPLAY_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// How long an abandon or boundary settle may wait for a cancelled launch's
/// disposal receipt. A healthy monitor kills and reaps within milliseconds;
/// the cap only bounds a wedged child or monitor so the failure still
/// surfaces with its original cause.
const LAUNCH_DISPOSE_SETTLE_CAP: std::time::Duration = std::time::Duration::from_secs(3);

/// The first failure-record write of a hard-timeout boundary runs INLINE
/// under this short cap before the boundary returns: with a healthy KV the
/// terminal verdict is queryable at the instant the timeout error surfaces,
/// and only a genuinely slow store hands the record to the replay task.
const RECORD_INLINE_WINDOW: std::time::Duration = std::time::Duration::from_millis(300);

/// How long the hard-timeout boundary waits on the connection mutex for a
/// liveness answer. A mutex held by an in-flight handshake or a long tool
/// call must not stall the adjudication past the cleanup budget: on expiry
/// the boundary falls back to the commit stamp (a committed entry is spared
/// rather than killed on a busy lock; an uncommitted one tears down either
/// way).
#[cfg(not(test))]
const LIVE_PROBE_WINDOW: std::time::Duration = std::time::Duration::from_millis(200);
#[cfg(test)]
const LIVE_PROBE_WINDOW: std::time::Duration = std::time::Duration::from_millis(40);

/// The first projection-restore of a hard-timeout boundary runs INLINE
/// under this short cap before the boundary returns; a restore the cap
/// cuts off is handed to a detached task that keeps retrying.
const RESTORE_INLINE_WINDOW: std::time::Duration = std::time::Duration::from_millis(300);
/// The commit-error undo's inline cap: generous, because this pass runs
/// while the span still owns the gate and must finish before the error
/// can reach a caller that might drop the runtime. Only a store slower
/// than this hands the undo to the detached replay owner.
const COMMIT_UNWIND_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// Total window the detached projection restore may retry for before
/// surfacing the failure in logs: long enough to outlive an extended KV
/// outage, short enough that a permanent outage is visible.
const RESTORE_REPLAY_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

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
            updated.tools = tools.clone();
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
            // marker, rewinds the readable tools surface (only bytes this
            // write actually landed), and records the failure in the Tools
            // phase.
            let undo = match crate::kv::ToolsProjectionUndo::capture(self, instance_id, &tools)
                .await
            {
                Ok(undo) => undo,
                Err(error) => {
                    // The snapshot precedes every commit write: nothing to
                    // undo but the pre-commit writes above.
                    tracing::warn!("snapshotting OpenAPI instance {instance_id} tools failed; rolling back the half-built connection: {error}");
                    self.unwind_openapi_precommit(instance_id, &instance).await;
                    self.record_failure_in_phase(instance_id, &error, FailurePhase::Tools, 0)
                        .await?;
                    return Err(error);
                }
            };
            let committed = async {
                self.mark_instance_applied(instance_id).await?;
                self.kernel
                    .runtime
                    .local_connections
                    .write()
                    .await
                    .insert(instance_id);
                self.write_instance_tool_surface(instance_id, &tools, true, &undo)
                    .await?;
                Ok(())
            }
            .await;
            if let Err(error) = committed {
                tracing::warn!("committing OpenAPI instance {instance_id} failed; rolling back the half-built connection: {error}");
                self.unwind_openapi_precommit(instance_id, &instance).await;
                if let Err(restore_error) = self
                    .restore_instance_tools_projection(
                        instance_id,
                        &undo,
                        self.kernel.execution.pool.connect_attempt(instance_id),
                    )
                    .await
                {
                    tracing::error!(
                        %instance_id,
                        "[CONNECT] OpenAPI commit rollback projection restore failed: {restore_error}"
                    );
                }
                self.record_failure_in_phase(instance_id, &error, FailurePhase::Tools, 0)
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
        // Held OUTSIDE the budgeted future: the hard timeout drops the span
        // but not this guard, so only a caller abandoning the whole connect
        // (external cancel — no boundary runs for it) fires the finalizer.
        // Disarmed once the in-place bookkeeping below has completed; an
        // abort during that bookkeeping double-adjudicates, which is safe —
        // every step (cancel requests, epoch-atomic removal, receipt
        // settlement, verdict recording) is idempotent.
        let mut cancel_guard = self.kernel.runtime.self_weak.get().cloned().map(|store| {
            SpanCancelGuard {
                store,
                instance_id,
                attempt: Arc::clone(&attempt),
                budget: hard_budget,
                completed: std::sync::atomic::AtomicBool::new(false),
            }
        });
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
        let outcome = match result {
            Ok(inner) => inner,
            Err(_) => {
                tracing::error!(
                    %instance_id,
                    budget_secs = hard_budget.as_secs(),
                    "[CONNECT] hard timeout: connect span exceeded the budget; recording terminal failure"
                );
                // The saved first failure is the caller's error too: the
                // clock only says the span ran out of budget, not why the
                // attempt failed. The boundary below adopts the same cause.
                let error = attempt.first_error().map_or_else(
                    || {
                        Error::new(
                            FailureCode::ConnectionTimedOut,
                            format!(
                                "service instance connect hard timeout: {instance_id}, budget={}s",
                                hard_budget.as_secs()
                            ),
                        )
                    },
                    |(code, message, _)| {
                        tracing::warn!(
                            %instance_id,
                            "[CONNECT] hard timeout surfaces the attempt's earlier failure to the caller"
                        );
                        Error::new(code, message)
                    },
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
        };
        if let Some(guard) = cancel_guard.as_mut() {
            guard.disarm();
        }
        outcome
    }

    /// Terminal bookkeeping for a connect attempt that ended without its
    /// span completing — the hard budget elapsed (in-place boundary) or the
    /// caller abandoned the connect (detached finalizer) — bounded by
    /// `budget` end to end. The budget caller still returns the timeout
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
        // on when the budget elapsed updated the slot before parking — read
        // fresh at the verdict below, and saved by the abandon path earlier.
        let cleanup_deadline = std::time::Instant::now() + budget;
        // Adjudicate on the pool's attempt counter — an atomic fact — not
        // under the connect gate: a fresh attempt holding the gate must not
        // delay this attempt's disposal, and the exemption verdict below is
        // about this attempt's own timeout, not gate-serialized state.
        if self.kernel.execution.pool.connect_attempt(instance_id) != claimed {
            tracing::info!(
                %instance_id,
                "[CONNECT] hard timeout's attempt was superseded; settling its launches and leaving the state to the current attempt"
            );
            self.settle_attempt_launches(instance_id, &attempt, cleanup_deadline)
                .await;
            return;
        }
        // Exemption needs BOTH facts of a fully-started connection: the
        // current generation's commit stamp AND a transport that is
        // still alive. The pool's own fast-reuse check uses the same
        // pair; a cleanup that only trusted the stamp spared a dead
        // entry behind a naturally-exited transport. The exemption still
        // settles this attempt's UNCLAIMED launches — a fallback or
        // displaced launch nobody took over must not outlive the attempt;
        // only the claimed live connection is spared.
        // Cancel this attempt's UNCLAIMED launches before any adjudication
        // await: a busy connection mutex must not delay the termination
        // requests (claimed launches — delivered winners — are untouched by
        // definition). The paths below re-request the same cancellation
        // idempotently.
        attempt.launch_receipts().request_cancel_all();
        let committed = self.connect_instance_committed(instance_id).await;
        // A committed entry is spared on a busy lock rather than killed:
        // the probe expiry means liveness is UNKNOWN, and the commit stamp
        // is the fact that protects the delivered winner. An uncommitted
        // entry tears down either way.
        let live = match tokio::time::timeout(
            LIVE_PROBE_WINDOW,
            self.kernel.execution.pool.is_connected(instance_id),
        )
        .await
        {
            Ok(live) => live,
            Err(_) => committed,
        };
        if committed && live {
            tracing::info!(
                %instance_id,
                "[CONNECT] hard timeout was the waiter's budget; a coalesced attempt completed this instance — leaving it running"
            );
            // Only launches this attempt still OWNS settle here: a fallback
            // or displaced launch nobody took over must not outlive the
            // attempt. The claimed live connection is spared by definition
            // and its receipt settles at its owner's own shutdown — making
            // the exemption wait a full cleanup budget for a receipt that
            // will only complete at disconnect once misreported a legal
            // winner as a disposal failure.
            self.settle_unclaimed_attempt_launches(instance_id, &attempt, cleanup_deadline)
                .await;
            return;
        }
        // Terminal failure. Teardown FIRST: every launch this attempt still
        // owns — claimed ones INCLUDED — is requested terminated. A claimed
        // launch is normally a delivered winner, but here the attempt has
        // lost the instance: not committed, transport not live. Its claimed
        // process is the undelivered connection of a dead attempt, and the
        // plain cancel pass above skips claimed receipts by definition —
        // so without this pass a foreign holder of the connection mutex
        // could keep the process alive past the budget. The termination
        // flows through the launch's monitor (the child's single owner)
        // and needs no connection lock. Idempotent against the earlier
        // cancel pass: both write the same slot value.
        attempt.launch_receipts().request_termination_all();
        #[cfg(test)]
        if instance_id
            == crate::identity::ServiceInstanceKey::new("dashiepoch", crate::ScopeRef::Store)
                .instance_id()
            && claimed == 1
        {
            DASHI_ENTER.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(5), DASHI_RESUME.notified())
                .await
                .unwrap();
        }
        // The verdict: an earlier failure the span already decided to
        // surface (saved by the abandon path before its cancellable
        // cleanup) is the REAL cause — the timeout only observed the
        // aftermath of a cleanup still awaiting a slow write. Preserve it;
        // only an attempt that died without one is ruled by the clock.
        let (verdict_error, verdict_phase) = attempt.first_error().map_or_else(
            || {
                let fallback = Error::new(error.code(), error.message().to_string());
                (fallback, attempt.current_phase())
            },
            |(code, message, phase)| {
                tracing::warn!(
                    %instance_id,
                    attempt = claimed,
                    "[CONNECT] hard timeout preserves the attempt's earlier failure as the verdict"
                );
                (Error::new(code, message), phase)
            },
        );
        let verdict_error = &verdict_error;
        // The generation this teardown may remove: adjudication read these
        // facts moments ago, and a successor can claim and connect before
        // the removal runs — a removal by instance would kill the
        // successor's just-built connection. The removal re-verifies
        // generation AND owning attempt inside the pool's write guard and
        // withdraws if the entry now belongs to a newer connection.
        let entry_epoch = self.kernel.execution.pool.current_connection_epoch(instance_id);
        // Terminal failure. Teardown FIRST: every launch this attempt still
        // owns is cancelled (requested above, before the adjudication
        // awaits) and its receipt awaited under one absolute
        // deadline, together with the pool removal (bounded on its own so a
        // wedged removal cannot eat the settlement — the receipts still
        // finish). Per-launch outcomes are kept even when the deadline
        // expires: a missing receipt is logged, never assumed, and never
        // discarded wholesale with an outer timeout.
        let removal = tokio::time::timeout(
            budget,
            async {
                match entry_epoch {
                    Some(epoch) => {
                        if !self
                            .kernel
                            .execution
                            .pool
                            .remove_if_current_generation_is(instance_id, epoch, claimed)
                            .await
                        {
                            tracing::info!(
                                %instance_id,
                                "[CONNECT] hard-timeout teardown left the entry alone: it now belongs to a newer connection or attempt"
                            );
                        }
                    }
                    None => {
                        tracing::info!(
                            %instance_id,
                            "[CONNECT] hard-timeout teardown found no pool entry to remove"
                        );
                    }
                }
            },
        );
        let settlement = attempt.launch_receipts().settle_all(cleanup_deadline);
        let (removal_result, outcomes) = tokio::join!(removal, settlement);
        match removal_result {
            Ok(()) => {}
            Err(_) => {
                tracing::error!(
                    %instance_id,
                    "[CONNECT] hard-timeout teardown wedged past the cleanup budget; the launches keep settling on their monitors"
                );
            }
        }
        for (launch, epoch, outcome) in &outcomes {
            if let crate::transport::LaunchOutcome::Failed(detail) = outcome {
                tracing::error!(
                    %instance_id,
                    attempt = claimed,
                    launch,
                    epoch,
                    %detail,
                    "[CONNECT] launch disposal failed at the hard-timeout boundary"
                );
            }
        }
        // A commit block the span never got to unwind (cancel mid-write)
        // never reached its own error branch: restore its registry,
        // ownership and readable projections here, from the snapshot it
        // stored before touching anything. The undo moves to its detached
        // owner the moment it leaves the slot; this boundary only waits
        // out the first pass, so a slow store can neither stall the
        // boundary's return nor drop the undo.
        if let Some(restore) = attempt.take_restore() {
            tracing::warn!(
                %instance_id,
                "[CONNECT] restoring registry and projections for a commit cancelled by the hard budget"
            );
            match self
                .kernel
                .runtime
                .self_weak
                .get()
                .and_then(std::sync::Weak::upgrade)
            {
                Some(store) => {
                    let done =
                        Self::spawn_commit_rollback(store, instance_id, restore);
                    if tokio::time::timeout(RESTORE_INLINE_WINDOW, done)
                        .await
                        .is_err()
                    {
                        tracing::error!(
                            %instance_id,
                            "[CONNECT] projection restore did not settle within its inline cap; the detached owner keeps retrying"
                        );
                    }
                }
                None => {
                    tracing::error!(
                        %instance_id,
                        "[CONNECT] projection restore could not start: the runtime handle is gone; the registry may hold half-committed state"
                    );
                }
            }
        }
        // The failure record: first attempt INLINE under a short cap, so a
        // healthy KV answers before this boundary returns and the terminal
        // verdict is queryable at the instant the timeout error surfaces.
        // Only a genuinely slow store hands the record to its own replay
        // task — a stalled state write can neither eat the cleanup budget
        // nor be dropped with it, and each replay re-checks the attempt
        // number and the stop desire while the state machine's
        // attempt-bound conditional write arbitrates the final landing.
        // Before the state write is even attempted, the verdict is PARKED
        // durably: a replay task dies with its runtime, the parked record
        // does not — boot and the instance's next connect pick it up by
        // attribution.
        let store = self
            .kernel
            .runtime
            .self_weak
            .get()
            .and_then(std::sync::Weak::upgrade);
        let mut parked = false;
        if let Some(store) = &store {
            match tokio::time::timeout(
                RECORD_INLINE_WINDOW,
                store.park_pending_connect_verdict(
                    instance_id,
                    verdict_error,
                    verdict_phase,
                    claimed,
                ),
            )
            .await
            {
                Ok(Ok(())) => parked = true,
                outcome => {
                    tracing::warn!(
                        %instance_id,
                        "[CONNECT] pending verdict park did not land ({outcome:?}); the replay keeps trying"
                    );
                }
            }
        }
        if let Some(store) = store {
            // Rebuilt per write rather than cloned: the boundary's error is
            // always the plain ConnectionTimedOut envelope (code + message
            // is all the record needs), and `Error` carries no Clone.
            let error_code = verdict_error.code();
            let error_message = verdict_error.message().to_string();
            let inline = tokio::time::timeout(
                RECORD_INLINE_WINDOW,
                store.record_failure_owned(
                    instance_id,
                    Error::new(error_code, error_message.clone()),
                    verdict_phase,
                    claimed,
                ),
            )
            .await;
            match inline {
                Ok(RecordOutcome::Landed) | Ok(RecordOutcome::Superseded) => {
                    let _ = store
                        .clear_pending_connect_verdict(instance_id, claimed)
                        .await;
                }
                outcome => {
                    tracing::warn!(
                        %instance_id,
                        "[CONNECT] hard-timeout failure record did not land inline \
                         ({outcome:?}); handing it to the replay task"
                    );
                    Self::spawn_verdict_replay(
                        store,
                        instance_id,
                        error_code,
                        error_message,
                        verdict_phase,
                        claimed,
                        parked,
                    );
                }
            }
        } else {
            tracing::warn!(
                %instance_id,
                "[CONNECT] store handle gone before the hard-timeout failure could be recorded"
            );
        }
    }

    /// Bound replay of one terminal verdict: parks it if not parked yet,
    /// re-attempts the owned record every 200 ms, clears the parked copy
    /// when the verdict lands or is superseded, and gives up after
    /// RECORD_REPLAY_WINDOW leaving the verdict parked — queryable for the
    /// next boot or connect. Shared by the hard-timeout boundary (inline
    /// record did not settle) and the abandon path (ordinary record
    /// failed): an ordinary error loses its terminal verdict just as hard
    /// as a timeout when the store wedges, so it rides the same vehicle.
    fn spawn_verdict_replay(
        store: std::sync::Arc<crate::store::MCPStore>,
        instance_id: InstanceId,
        error_code: crate::error::FailureCode,
        error_message: String,
        phase: crate::state::FailurePhase,
        claimed: u64,
        mut parked: bool,
    ) {
        tokio::spawn(async move {
            let replay_deadline = std::time::Instant::now() + RECORD_REPLAY_WINDOW;
            loop {
                if !parked {
                    parked = tokio::time::timeout(
                        RECORD_INLINE_WINDOW,
                        store.park_pending_connect_verdict(
                            instance_id,
                            &Error::new(error_code, error_message.clone()),
                            phase,
                            claimed,
                        ),
                    )
                    .await
                    .is_ok_and(|result| result.is_ok());
                }
                // The window must hold even while a single record call
                // hangs: each attempt gets the remaining budget, so a
                // wedged record cannot push the replay past its deadline.
                let now = std::time::Instant::now();
                let budget = if replay_deadline > now {
                    replay_deadline - now
                } else {
                    std::time::Duration::from_millis(1)
                };
                match tokio::time::timeout(
                    budget,
                    store.record_failure_owned(
                        instance_id,
                        Error::new(error_code, error_message.clone()),
                        phase,
                        claimed,
                    ),
                )
                .await
                {
                    Ok(RecordOutcome::Landed | RecordOutcome::Superseded) => {
                        let _ = store
                            .clear_pending_connect_verdict(instance_id, claimed)
                            .await;
                        return;
                    }
                    Ok(RecordOutcome::Retry) => {
                        tracing::warn!(
                            %instance_id,
                            "[CONNECT] failure record rejected, replaying once state writes recover"
                        );
                    }
                    Err(_elapsed) => {
                        tracing::error!(
                            %instance_id,
                            "[CONNECT] failure record outlasted the replay window mid-call; the parked verdict stays queryable for the next backfill"
                        );
                        return;
                    }
                }
                if std::time::Instant::now() >= replay_deadline {
                    tracing::error!(
                        %instance_id,
                        "[CONNECT] failure record never landed within the replay window; the parked verdict stays queryable for the next backfill"
                    );
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        });
    }

    /// Cancel and settle every launch an attempt still owns, under one
    /// absolute deadline. Claimed launches — live pool connections — are
    /// spared by the cancellation; their receipts settle at their owner's
    /// own shutdown.
    async fn settle_attempt_launches(
        &self,
        instance_id: InstanceId,
        attempt: &ConnectAttemptSlot,
        deadline: std::time::Instant,
    ) {
        attempt.launch_receipts().request_cancel_all();
        let outcomes = attempt.launch_receipts().settle_all(deadline).await;
        for (launch, epoch, outcome) in outcomes {
            if let crate::transport::LaunchOutcome::Failed(detail) = outcome {
                tracing::error!(
                    %instance_id,
                    attempt = attempt.claimed(),
                    launch,
                    epoch,
                    %detail,
                    "[CONNECT] launch disposal failed at the hard-timeout boundary"
                );
            }
        }
    }

    /// Settle only the launches nobody claimed, under one absolute deadline:
    /// the exempt-winner shape. The claimed live connection keeps its
    /// receipt — it is the winner being spared, and its disposal completes
    /// at its owner's own shutdown, not inside this boundary's budget.
    async fn settle_unclaimed_attempt_launches(
        &self,
        instance_id: InstanceId,
        attempt: &ConnectAttemptSlot,
        deadline: std::time::Instant,
    ) {
        let outcomes = attempt.launch_receipts().settle_unclaimed(deadline).await;
        for (launch, epoch, outcome) in outcomes {
            if let crate::transport::LaunchOutcome::Failed(detail) = outcome {
                tracing::error!(
                    %instance_id,
                    attempt = attempt.claimed(),
                    launch,
                    epoch,
                    %detail,
                    "[CONNECT] launch disposal failed at the hard-timeout boundary"
                );
            }
        }
    }

    /// Unwind the writes that precede the OpenAPI commit transaction: the
    /// registry back to its snapshot, the local ownership entry and the
    /// applied-config marker dropped, the pool shell removed.
    async fn unwind_openapi_precommit(
        &self,
        instance_id: InstanceId,
        instance: &crate::registry::ServiceInstance,
    ) {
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
        if let Err(error) = self.upsert_instance_projection(instance_id).await {
            tracing::error!(
                %instance_id,
                "[CONNECT] OpenAPI commit rollback applied-entity restore failed: {error}"
            );
        }
    }

    /// The registry, ownership and projection writes of a cancelled or
    /// failed commit, undone from the snapshot the commit stored before it
    /// touched anything. Every write step first re-checks that the
    /// capturing attempt still owns the instance: a successor that claimed
    /// the instance (and possibly committed a Ready connection) mid-restore
    /// keeps everything it wrote, and the rollback abandons instead of
    /// resurrecting stale state over it.
    async fn restore_instance_commit(
        &self,
        instance_id: &InstanceId,
        restore: &InstanceRestorePoint,
    ) -> Result<()> {
        // Ownership arbitration at the commit stamp: the undo gives way
        // only when a NEWER generation actually committed — a successor
        // that merely claimed (or claimed and failed) must inherit the
        // restored surface, not an orphaned half-commit. Our own attempt
        // never stamped (the commit block failed), so a stamp here always
        // belongs to a successor.
        let superseded = || {
            self.kernel.execution.pool.connection_committed(*instance_id)
        };
        if superseded() {
            tracing::info!(
                %instance_id,
                attempt = restore.attempt,
                "[CONNECT] commit rollback abandoned before its first write: a newer attempt owns the instance"
            );
            return Ok(());
        }
        self.kernel
            .control
            .registry
            .register_instance(restore.instance.clone())
            .await;
        if superseded() {
            tracing::info!(
                %instance_id,
                attempt = restore.attempt,
                "[CONNECT] commit rollback abandoned after the registry restore: a newer attempt owns the instance"
            );
            return Ok(());
        }
        self.kernel
            .runtime
            .local_connections
            .write()
            .await
            .remove(instance_id);
        self.restore_instance_tools_projection(*instance_id, &restore.tools, restore.attempt)
            .await?;
        if superseded() {
            tracing::info!(
                %instance_id,
                attempt = restore.attempt,
                "[CONNECT] commit rollback abandoned before the applied-entity restore: a newer attempt owns the instance"
            );
            return Ok(());
        }
        self.upsert_instance_projection(*instance_id).await
    }

    /// Hands a failed commit's undo to a detached owner the cancellation
    /// that killed the commit cannot reach: the restore point moves into
    /// the owner before the caller awaits anything, so dropping the span
    /// between the error and the rollback can no longer drop the undo.
    /// The owner is an OS thread with its own single-thread runtime — a
    /// caller that returns the error and drops its runtime must not drop
    /// the undo with it, and a task spawned on that runtime would. Each
    /// pass serializes against same-instance commits on the connect gate
    /// and re-checks ownership inside it; passes run to natural
    /// completion (the owner blocks no caller — the caller's inline wait
    /// is bounded separately), because cutting a slow pass and restarting
    /// it means a sustained slow store could never let any pass finish.
    /// The replay window bounds the whole loop. The receiver settles once
    /// the undo reached a terminal state — restored, superseded by a
    /// newer attempt, or replay exhausted — so the caller can await it
    /// briefly and log the outcome without ever owning the rollback
    /// itself.
    fn spawn_commit_rollback(
        store: std::sync::Arc<MCPStore>,
        instance_id: InstanceId,
        restore: InstanceRestorePoint,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (done, done_rx) = tokio::sync::oneshot::channel();
        // The owner runtime is built before the thread: a build failure
        // must not leave the caller waiting on a receiver nobody signals.
        let owner_runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!(
                    %instance_id,
                    "[CONNECT] commit rollback could not start its owner runtime: {error}"
                );
                let _ = done.send(());
                return done_rx;
            }
        };
        let spawned = std::thread::Builder::new()
            .name(format!("commit-rollback-{instance_id}"))
            .spawn(move || {
                owner_runtime.block_on(async move {
                    let deadline = std::time::Instant::now() + RESTORE_REPLAY_WINDOW;
                    let connect_gate =
                        store.kernel.execution.pool.connect_guard(instance_id).await;
                    loop {
                        let gate = connect_gate.lock().await;
                        // Stamp-based ownership: a successor that COMMITTED
                        // owns the surface and the undo withdraws. A
                        // successor that merely claimed — or claimed and
                        // failed without ever committing — does not orphan
                        // the undo: the retry continues until the surface
                        // is back at the last real commit or a committed
                        // successor takes it.
                        if store.kernel.execution.pool.connection_committed(instance_id) {
                            tracing::info!(
                                %instance_id,
                                attempt = restore.attempt,
                                "[CONNECT] commit rollback abandoned at the gate: a newer attempt committed the instance"
                            );
                            break;
                        }
                        let settled =
                            match store.restore_instance_commit(&instance_id, &restore).await {
                                Ok(()) => true,
                                Err(error) => {
                                    tracing::warn!(
                                        %instance_id,
                                        "[CONNECT] commit rollback pass failed, retrying: {error}"
                                    );
                                    false
                                }
                            };
                        if settled {
                            break;
                        }
                        if std::time::Instant::now() >= deadline {
                            tracing::error!(
                                %instance_id,
                                attempt = restore.attempt,
                                "[CONNECT] commit rollback never completed within the replay window; the pre-commit snapshot is in the logs and the registry may hold half-committed state"
                            );
                            break;
                        }
                        drop(gate);
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                });
                let _ = done.send(());
            });
        if let Err(error) = spawned {
            // The receiver never settles: the caller's inline wait observes
            // the dropped channel and logs the unsettled outcome.
            tracing::error!(
                %instance_id,
                "[CONNECT] commit rollback could not spawn its owner: {error}; the registry may hold half-committed state"
            );
        }
        done_rx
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
    /// launches, through the disconnect) is disposed, every launch the
    /// attempt still owns is cancelled and its receipt awaited, and a failed
    /// record is logged, never allowed to replace the original cause.
    /// Without the explicit cancellation an inner connect timeout returned
    /// while the still-running monitor polled on — the handshake never
    /// delivered a `StdioProcess`, so nothing had ever asked the launch to
    /// die, and the whole process group outlived the failed attempt.
    async fn abandon_partial_connection(
        &self,
        instance_id: InstanceId,
        error: Error,
        phase: FailurePhase,
        attempt: &ConnectAttemptSlot,
    ) -> Error {
        // The cause is saved BEFORE any cancellable cleanup: the failure
        // record's own state write can be slow, and a hard budget firing
        // while this abandon is still awaiting must leave the boundary the
        // real cause, not a timeout that only observed the aftermath.
        attempt.set_first_error(&error, phase);
        // The removal is generation-scoped: on the commit-error path the
        // gate was already released for the undo owner, so a successor may
        // have claimed and added its own entry while this abandon ran —
        // only this attempt's own entry is ours to remove.
        let entry_epoch = self.kernel.execution.pool.current_connection_epoch(instance_id);
        if let Some(epoch) = entry_epoch {
            self.kernel
                .execution
                .pool
                .remove_if_current_generation_is(instance_id, epoch, attempt.claimed())
                .await;
        }
        attempt.launch_receipts().request_cancel_all();
        let outcomes = attempt
            .launch_receipts()
            .settle_all(std::time::Instant::now() + LAUNCH_DISPOSE_SETTLE_CAP)
            .await;
        for (launch, epoch, outcome) in outcomes {
            if let crate::transport::LaunchOutcome::Failed(detail) = outcome {
                tracing::error!(
                    %instance_id,
                    attempt = attempt.claimed(),
                    launch,
                    epoch,
                    %detail,
                    "[CONNECT] launch disposal failed while abandoning a half-built connection"
                );
            }
        }
        if let Err(record_error) = self
            .record_failure_in_phase(instance_id, &error, phase, attempt.claimed())
            .await
        {
            // A rejected transition (e.g. desired stopped) must not mask
            // the real cause: the caller still gets the original error.
            tracing::warn!(
                %instance_id,
                "[CONNECT] could not record the failure of a half-built connect: {record_error}"
            );
            // The verdict never landed: park it durably and hand the
            // landing to the shared bounded replay — an ordinary error's
            // terminal verdict survives a wedged store exactly like a
            // hard-timeout one does.
            if let Some(store) = self
                .kernel
                .runtime
                .self_weak
                .get()
                .and_then(std::sync::Weak::upgrade)
            {
                Self::spawn_verdict_replay(
                    store,
                    instance_id,
                    error.code(),
                    error.message().to_string(),
                    phase,
                    attempt.claimed(),
                    false,
                );
            }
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
    /// One state write inside the budgeted connect span. A write that gives
    /// up at its per-op deadline (the lock is already released, so a wedged
    /// backend cannot queue the successor's traffic behind it) is a stall of
    /// the STATE column, not a verdict for this connection: park until the
    /// hard budget elapses so the boundary adjudicates the attempt — teardown
    /// plus a recorded failure when uncommitted, a spared live connection
    /// when committed — exactly as a pre-deadline stall would have. The park
    /// never resolves; the budget timeout drops this span and rules.
    async fn dispatch_state_in_budget(
        &self,
        instance_id: InstanceId,
        event: ServiceStateEvent,
    ) -> Result<()> {
        match self
            .kernel
            .control
            .state
            .dispatch(instance_id, event, Self::now_timestamp())
            .await
        {
            Ok(_) => Ok(()),
            Err(crate::state::ServiceStateManagerError::Deadline) => {
                tracing::error!(
                    %instance_id,
                    "[CONNECT] state write stalled past its per-op deadline; parking for the budget boundary to adjudicate"
                );
                std::future::pending::<()>().await;
                unreachable!("pending never resolves")
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn connect_wired_instance(
        &self,
        instance_id: InstanceId,
        instance: crate::registry::ServiceInstance,
        automatic_retry: bool,
        attempt: &ConnectAttemptSlot,
    ) -> Result<()> {
        let connect_gate = self.kernel.execution.pool.connect_guard(instance_id).await;
        let connect_gate_guard = connect_gate.lock().await;
        // Before the floor read: a verdict parked by a dead predecessor (its
        // replay task died with the runtime) lands HERE if boot missed it, so
        // the persisted state already follows that attempt when the floor is
        // taken — the claim above it then stays consistent with the verdict.
        if let Err(error) = self.backfill_pending_connect_verdicts().await {
            tracing::warn!(
                %instance_id,
                "pending connect-verdict backfill failed: {error}"
            );
        }
        // This span now owns the instance's connect state: later timeout
        // cleanups compare against this number. The claim floors at the
        // attempt the persisted state already follows — after a reload the
        // in-process counter restarts at zero while the state carries the
        // previous life's number, and a claim below that floor would make
        // the state machine refuse this attempt's verdict as stale.
        let persisted_attempt = self
            .kernel
            .control
            .state
            .get(instance_id)
            .await?
            .map(|state| state.connect_attempt)
            .unwrap_or(0);
        // A verdict parked for a previous incarnation keeps its number
        // durably; a fresh pool after a restart counts from zero. The
        // claim floor rises above every parked berth so a reused number
        // can never let an old verdict adjudicate a connection it never
        // saw.
        let parked_floor = self.max_parked_verdict_attempt(instance_id).await?;
        attempt.claim(self.kernel.execution.pool.claim_connect_attempt(
            instance_id,
            persisted_attempt.max(parked_floor),
        ));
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
                self.dispatch_state_in_budget(
                    instance_id,
                    ServiceStateEvent::AttributedTransportConnected {
                        attempt: attempt.claimed(),
                    },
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
                    .dispatch_state_in_budget(
                        instance_id,
                        ServiceStateEvent::ToolSyncSucceeded {
                            tools: synced.iter().map(|tool| tool.name.clone()).collect(),
                        },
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
            // The user stopped the instance after the worker saw a scheduled
            // recovery; the automatic path must never flip desired back to
            // Running — only a user-initiated start owns that transition.
            if service_state.desired == crate::state::DesiredState::Stopped {
                return Err(Error::new(
                    FailureCode::Internal,
                    format!(
                        "instance stopped by user; scheduled recovery cancelled: {instance_id}"
                    ),
                ));
            }
            if Self::retry_exhausted(&service_state, now) {
                // Past the hard budget the worker would re-fire this connect
                // every tick; land the terminal state once so "why no more
                // attempts" is queryable instead of staying stuck in Waiting.
                if let RecoveryState::Waiting { attempt, .. } = service_state.recovery {
                    let failure = service_state.failure.clone().unwrap_or_else(|| FailureInfo {
                        phase: FailurePhase::Recovery,
                        code: crate::error::FailureCode::Internal,
                        retryable: false,
                        message: "reconnect budget exhausted before the next attempt".to_string(),
                        since: Self::now_timestamp(),
                    });
                    self.kernel
                        .control
                        .state
                        .dispatch(
                            instance_id,
                            ServiceStateEvent::RecoveryExhausted { attempts: attempt, failure },
                            Self::now_timestamp(),
                        )
                        .await?;
                }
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
            match service_state.recovery {
                RecoveryState::Waiting { attempt, .. } => {
                    self.dispatch_state_in_budget(
                        instance_id,
                        ServiceStateEvent::RecoveryProbeStarted { attempt },
                    )
                    .await?;
                }
                // Idle here means the pending recovery was consumed by a stop
                // (rejected above) or a concurrent connect; no start event is
                // dispatched from the automatic path.
                RecoveryState::Idle | RecoveryState::Probing { .. } => {}
                RecoveryState::Exhausted { .. } => {
                    unreachable!("exhausted recovery rejected above")
                }
            }
        } else {
            self.dispatch_state_in_budget(
                instance_id,
                ServiceStateEvent::AttributedStartRequested {
                    attempt: attempt.claimed(),
                },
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
                    .abandon_partial_connection(instance_id, error, lifecycle_phase, attempt)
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
            let hold_ms = budget_holds::hold_ms(
                budget_holds::Lane::Rebuild,
                self.kernel.persistence.kv.injection_scope(),
                instance_id,
            );
            if hold_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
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
            .add(
                instance_id,
                &instance.service_name,
                transport_config,
                attempt.claimed(),
            )
            .await;
        attempt.set_phase(FailurePhase::Transport);
        let connect_result: Result<()> = match tokio::time::timeout(
            connect_timeout,
            self.kernel
                .execution
                .pool
                .connect_with_launches(instance_id, attempt.launch_receipts()),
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
                .abandon_partial_connection(instance_id, error, attempt.current_phase(), attempt)
                .await);
        }
        if let Err(error) = self
            .dispatch_state_in_budget(
                instance_id,
                ServiceStateEvent::AttributedTransportConnected {
                    attempt: attempt.claimed(),
                },
            )
            .await
        {
            return Err(self
                .abandon_partial_connection(instance_id, error, attempt.current_phase(), attempt)
                .await);
        }

        // Run startup probe before declaring the service connected. For OpenAPI virtual
        // instances this is skipped; availability is determined by HTTP requests.
        if !self.is_openapi_virtual_instance(instance_id).await? {
            if let Some(supervisor) = self.kernel.execution.supervisor.get() {
                attempt.set_phase(FailurePhase::Health);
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
                        return Err(self
                            .abandon_partial_connection(instance_id, error, FailurePhase::Health, attempt)
                            .await);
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

        if let Err(error) = self
            .dispatch_state_in_budget(
                instance_id,
                ServiceStateEvent::HealthObserved {
                    health: HealthState::Healthy,
                    metrics: HealthMetrics::default(),
                    failure: None,
                },
            )
            .await
        {
            return Err(self
                .abandon_partial_connection(instance_id, error, attempt.current_phase(), attempt)
                .await);
        }
        // The attempt's phase must be Tools BEFORE the first awaitable
        // operation of the tools span (the sync announcement dispatch). A hard
        // timeout that fires inside that dispatch — or a stalled subscriber
        // eating the publish wait — must still settle the failure in the
        // phase the attempt was actually in, not the stale earlier phase.
        attempt.set_phase(FailurePhase::Tools);
        if let Err(error) = self
            .dispatch_state_in_budget(instance_id, ServiceStateEvent::ToolSyncStarted)
            .await
        {
            // A direct dispatch error here used to return through `?` and
            // leak the live half-built entry with no failure record at all.
            return Err(self
                .abandon_partial_connection(instance_id, error, attempt.current_phase(), attempt)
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
                    let hold_ms = budget_holds::hold_ms(
                        budget_holds::Lane::Tools,
                        self.kernel.persistence.kv.injection_scope(),
                        instance_id,
                    );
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
                    .abandon_partial_connection(instance_id, error, FailurePhase::Tools, attempt)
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
        updated.tools = tool_infos.clone();
        // Snapshot BEFORE the commit block rewrites anything: the registry
        // as it was in `instance`, the readable tools surface bytes in
        // `undo`. A commit the span never got to unwind (hard budget
        // cancels it mid-write) is restored by the timeout's cleanup from
        // this point; an inline commit error unwinds through the same
        // restore point.
        let undo = match crate::kv::ToolsProjectionUndo::capture(self, instance_id, &tool_infos)
            .await
        {
            Ok(undo) => undo,
            Err(error) => {
                // The snapshot is taken before any commit write: with it
                // gone there is nothing to undo — fail before touching
                // anything.
                return Err(self
                    .abandon_partial_connection(instance_id, error, FailurePhase::Tools, attempt)
                    .await);
            }
        };
        attempt.store_restore(
            instance.clone(),
            std::sync::Arc::clone(&undo),
            attempt.claimed(),
        );
        self.kernel
            .control
            .registry
            .register_instance(updated)
            .await;
        // The three durable writes below are one transaction. A failure in
        // any of them must not strand a half-built connection: the restore
        // point above unwinds the registry, local ownership and the tools
        // surface (only bytes this write actually landed, never a
        // successor's), and the pool entry is dropped (it was never
        // stamped, so no fast path can reuse it). The attempt ends in the
        // Tools phase carrying the original error; a failed restore or
        // record is logged, never allowed to replace that error.
        let committed = async {
            self.mark_instance_applied(instance_id).await?;
            self.kernel
                .runtime
                .local_connections
                .write()
                .await
                .insert(instance_id);
            self.write_instance_tool_surface(instance_id, &tool_infos, true, &undo)
                .await?;
            Ok(())
        }
        .await;
        if let Err(error) = committed {
            tracing::warn!("committing {instance_id} failed; rolling back the half-built connection: {error}");
            // The undo belongs to a DETACHED owner, never to this span's
            // future: a hard budget firing while the owner works must drop
            // the span, not the undo. The gate is released FIRST so the
            // owner can serialize its passes on it — holding it here would
            // deadlock the handoff. From the release a successor may
            // claim; the owner's commit-stamp checks arbitrate: a
            // committed successor keeps its surface, a claimed-and-failed
            // one inherits the restored one. The span still waits out the
            // first pass inline (bounded), so in the common case the undo
            // is complete before the error reaches any caller that might
            // drop the runtime afterwards.
            if let Some(restore) = attempt.take_restore() {
                drop(connect_gate_guard);
                match self
                    .kernel
                    .runtime
                    .self_weak
                    .get()
                    .and_then(std::sync::Weak::upgrade)
                {
                    Some(store) => {
                        let owner = Self::spawn_commit_rollback(store, instance_id, restore);
                        match tokio::time::timeout(COMMIT_UNWIND_WINDOW, owner).await {
                            Ok(Ok(())) => {
                                tracing::info!(
                                    %instance_id,
                                    "[CONNECT] commit rollback completed before the error returned"
                                );
                            }
                            outcome => {
                                tracing::warn!(
                                    %instance_id,
                                    "[CONNECT] inline undo pass did not settle ({outcome:?}); the detached owner keeps retrying"
                                );
                            }
                        }
                    }
                    None => {
                        tracing::error!(
                            %instance_id,
                            "[CONNECT] commit rollback could not start: the runtime handle is gone; the registry may hold half-committed state"
                        );
                    }
                }
            }
            return Err(self
                .abandon_partial_connection(instance_id, error, FailurePhase::Tools, attempt)
                .await);
        }
        // Nothing is cleared here: the snapshot stays until the commit
        // stamp lands. The window between the durable writes and the stamp
        // (predecessor settlement, route replay) is still undoable — a
        // hard budget firing there takes the restore point and rolls the
        // half-commit back. The commit-ownership moment and the moment the
        // undo right is given up must be the same moment.
        // Test-only hold in exactly that window: the cancellation point of
        // the before-stamp regression, where every durable write has
        // landed but no commit stamp protects them yet.
        #[cfg(test)]
        {
            let hold_ms = budget_holds::hold_ms(
                budget_holds::Lane::PreStamp,
                self.kernel.persistence.kv.injection_scope(),
                instance_id,
            );
            if hold_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
            }
        }

        // A handshake fallback's failed predecessor owes its receipt the
        // same read a teardown gives one: consume what this attempt still
        // owns before the success returns, so a disposal anomaly is logged
        // next to the success instead of vanishing with the attempt slot.
        // Claimed launches — the live connection itself — stay with their
        // long-term owner. The predecessors were already cancelled by the
        // fallback's failed attempt, so this usually just reads the
        // monitor's freshly completed disposal.
        attempt.launch_receipts().request_cancel_all();
        let outcomes = attempt
            .launch_receipts()
            .settle_unclaimed(std::time::Instant::now() + LAUNCH_DISPOSE_SETTLE_CAP)
            .await;
        for (launch, epoch, outcome) in outcomes {
            if let crate::transport::LaunchOutcome::Failed(detail) = outcome {
                tracing::error!(
                    %instance_id,
                    attempt = attempt.claimed(),
                    launch,
                    epoch,
                    %detail,
                    "[CONNECT] a failed handshake predecessor's disposal did not settle cleanly"
                );
            }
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
        // The commit stamp is the ownership moment: from here the undo
        // right is given up. Everything the span wrote before this line
        // was still undoable; everything after is a committed connection.
        attempt.clear_restore();
        self.dispatch_state_in_budget(
            instance_id,
            ServiceStateEvent::ToolSyncSucceeded {
                tools: tool_names,
            },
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

/// Boundary-park seams for the adopted epoch-window regression: the
/// terminal boundary notifies on arrival and parks until the test has
/// installed a Ready successor behind it. Test-only; never compiled into
/// release builds.
#[cfg(test)]
pub(crate) static DASHI_ENTER: tokio::sync::Notify = tokio::sync::Notify::const_new();
#[cfg(test)]
pub(crate) static DASHI_RESUME: tokio::sync::Notify = tokio::sync::Notify::const_new();
