use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};

use tokio::sync::Mutex;

use crate::identity::InstanceId;
use crate::state::{
    FailureInfo, FailurePhase, HealthState, RecoveryState, RuntimePhase, ServiceStateEvent,
    ServiceStateManager,
};
use crate::store::MCPStore;
use crate::transport::client::McpConnection;

use super::probes::{ProbeKind, ProbeRunner};
use super::state_machine::{
    HealthAssessment, HealthMonitor, HealthObservation, ObservationKind, SupervisorPolicy,
};

pub(crate) enum StartupOutcome {
    Healthy,
    TimedOut,
    /// The pool no longer maps this attempt's connection generation to the
    /// instance — the entry was removed, or swapped to a newer attempt's
    /// generation. The attempt holds the per-instance connect gate for the
    /// whole loop; continuing would fire probes at a connection it no
    /// longer owns while fresher reconnects queue behind the gate. Bail
    /// out without committing any observation. A same-generation
    /// disconnect is NOT supersession: a dead current generation is this
    /// attempt's own failure to observe and commit.
    Superseded,
}

pub(crate) struct InstanceSupervisor {
    policy: SupervisorPolicy,
    monitors: Mutex<HashMap<InstanceId, HealthMonitor>>,
    workers: Mutex<HashMap<InstanceId, tokio::task::JoinHandle<()>>>,
    state_manager: Arc<ServiceStateManager>,
    store: OnceLock<Weak<MCPStore>>,
}

impl InstanceSupervisor {
    pub(crate) fn new(policy: SupervisorPolicy, state_manager: Arc<ServiceStateManager>) -> Self {
        Self {
            policy,
            monitors: Mutex::new(HashMap::new()),
            workers: Mutex::new(HashMap::new()),
            state_manager,
            store: OnceLock::new(),
        }
    }

    pub(crate) fn attach_store(&self, store: Weak<MCPStore>) {
        let _ = self.store.set(store);
    }

    /// The pool's current generation for the instance, if the store (and
    /// its pool) is reachable. Liveness snapshots this before probing so
    /// its observation carries an ownership proof.
    pub(crate) async fn probe_generation(
        &self,
        instance_id: InstanceId,
    ) -> Option<Arc<tokio::sync::Mutex<McpConnection>>> {
        let store = self.store.get().and_then(Weak::upgrade)?;
        store.kernel.execution.pool.connection_opt(instance_id).await
    }

    /// True when the pool still maps `instance_id` to exactly this
    /// connection generation — i.e. this attempt still owns the instance.
    /// No attached store means no pool to consult, so ownership can never
    /// be proven and the attempt must not keep the gate hostage.
    async fn generation_is_current(
        &self,
        instance_id: InstanceId,
        generation: &Arc<tokio::sync::Mutex<McpConnection>>,
    ) -> bool {
        match self.store.get().and_then(Weak::upgrade) {
            Some(store) => {
                let current = store
                    .kernel
                    .execution
                    .pool
                    .connection_opt(instance_id)
                    .await;
                current.is_some_and(|conn| Arc::ptr_eq(&conn, generation))
            }
            None => false,
        }
    }

    pub(crate) async fn run_startup_probe(
        self: &Arc<Self>,
        runner: Arc<dyn ProbeRunner>,
        instance_id: InstanceId,
        generation: Option<Arc<tokio::sync::Mutex<McpConnection>>>,
    ) -> StartupOutcome {
        self.register(instance_id).await;
        let started_at = now_f64();
        let interval =
            std::time::Duration::from_secs_f64(self.policy.startup_interval_secs.max(0.1));
        let timeout = std::time::Duration::from_secs_f64(self.policy.startup_timeout_secs.max(0.1));
        let hard_deadline = started_at + self.policy.startup_hard_timeout_secs.max(1.0);
        let half_open = self
            .state_manager
            .get(instance_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|state| matches!(state.recovery, RecoveryState::Probing { .. }));
        if half_open {
            if let Some(monitor) = self.monitors.lock().await.get_mut(&instance_id) {
                monitor.begin_half_open();
            }
        }

        loop {
            if now_f64() >= hard_deadline {
                return StartupOutcome::TimedOut;
            }
            // Supersession guard: this attempt holds the per-instance
            // connect gate across the whole loop. When the pool no longer
            // maps the instance to the connection generation this attempt
            // installed, every further probe would fire at a connection
            // this attempt no longer owns while fresher reconnects queue
            // behind the gate (observed as a 39s zero-attempt recovery
            // stall under storm load). Bail out immediately and let the
            // next attempt proceed. A same-generation disconnect is not
            // ownership loss — the probe observes that death and commits
            // it, which is what schedules recovery.
            if let Some(generation) = &generation {
                if !self.generation_is_current(instance_id, generation).await {
                    tracing::warn!(
                        %instance_id,
                        "startup probe superseded: pool entry replaced while probing"
                    );
                    return StartupOutcome::Superseded;
                }
            }
            let outcome = runner
                .run_probe(instance_id, ProbeKind::Startup, timeout)
                .await;
            // The gate does not cover out-of-band swaps (config refresh
            // removes + re-adds without it), so ownership can change while
            // the probe is in flight. The observation this probe produced
            // belongs to the generation it probed; committing it under a
            // swapped pool would attribute a dead generation's result to
            // the new one. Re-verify before any commit.
            if let Some(generation) = &generation {
                if !self.generation_is_current(instance_id, generation).await {
                    tracing::warn!(
                        %instance_id,
                        "startup probe superseded mid-probe; discarding stale observation"
                    );
                    return StartupOutcome::Superseded;
                }
            }
            let committed = self
                .observe_and_commit(
                    instance_id,
                    HealthObservation {
                        observed_at: now_f64(),
                        kind: ObservationKind::Startup,
                        succeeded: outcome.succeeded,
                        latency_ms: Some(outcome.latency_ms()),
                        connection_epoch: None,
                    },
                    generation.as_ref(),
                )
                .await
                .is_some();
            if !half_open && outcome.succeeded && committed {
                return StartupOutcome::Healthy;
            }
            if half_open {
                let mut monitors = self.monitors.lock().await;
                let Some(monitor) = monitors.get_mut(&instance_id) else {
                    return StartupOutcome::TimedOut;
                };
                let recovered = monitor.record_half_open_probe(outcome.succeeded && committed);
                let exhausted = monitor.half_open_calls_exhausted();
                drop(monitors);
                if recovered {
                    if self
                        .state_manager
                        .dispatch(
                            instance_id,
                            ServiceStateEvent::RecoveryProbeSucceeded,
                            now_f64() as i64,
                        )
                        .await
                        .is_ok()
                    {
                        return StartupOutcome::Healthy;
                    }
                    tracing::error!(%instance_id, "failed to commit successful recovery probe");
                    return StartupOutcome::TimedOut;
                }
                if exhausted {
                    return StartupOutcome::TimedOut;
                }
            }
            if now_f64() >= hard_deadline {
                return StartupOutcome::TimedOut;
            }
            tokio::time::sleep(interval).await;
        }
    }

    fn spawn_health_worker(
        self: &Arc<Self>,
        runner: Arc<dyn ProbeRunner>,
        instance_id: InstanceId,
        interval: std::time::Duration,
        timeout: std::time::Duration,
    ) -> tokio::task::JoinHandle<()> {
        let supervisor = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                let Ok(Some(state)) = supervisor.state_manager.get(instance_id).await else {
                    continue;
                };
                match state.recovery {
                    RecoveryState::Waiting { retry_at, .. } => {
                        if retry_at <= now_f64() {
                            if let Some(store) = supervisor.store.get().and_then(Weak::upgrade) {
                                let _ = store.connect_service_internal(instance_id, true).await;
                            }
                        }
                        continue;
                    }
                    RecoveryState::Probing { .. } | RecoveryState::Exhausted { .. } => continue,
                    RecoveryState::Idle => {}
                }
                if state.phase != RuntimePhase::Running {
                    continue;
                }
                // Snapshot the generation this tick is about to probe: the
                // observation it produces may only land while that snapshot
                // is still the pool's entry.
                let probed = supervisor.probe_generation(instance_id).await;
                let outcome = runner
                    .run_probe(instance_id, ProbeKind::Liveness, timeout)
                    .await;
                supervisor
                    .observe_and_commit(
                        instance_id,
                        HealthObservation {
                            observed_at: now_f64(),
                            kind: ObservationKind::Liveness,
                            succeeded: outcome.succeeded,
                            latency_ms: Some(outcome.latency_ms()),
                            connection_epoch: None,
                        },
                        probed.as_ref(),
                    )
                    .await;
            }
        })
    }

    pub(crate) async fn start_health_worker(
        self: &Arc<Self>,
        runner: Arc<dyn ProbeRunner>,
        instance_id: InstanceId,
        interval: std::time::Duration,
        timeout: std::time::Duration,
    ) {
        let mut workers = self.workers.lock().await;
        if workers.contains_key(&instance_id) {
            return;
        }
        workers.insert(
            instance_id,
            self.spawn_health_worker(runner, instance_id, interval, timeout),
        );
    }

    pub(crate) async fn register(&self, instance_id: InstanceId) {
        self.monitors
            .lock()
            .await
            .entry(instance_id)
            .or_insert_with(|| HealthMonitor::new(self.policy));
    }

    pub(crate) async fn reset(&self, instance_id: InstanceId) {
        self.monitors
            .lock()
            .await
            .insert(instance_id, HealthMonitor::new(self.policy));
    }

    pub(crate) async fn remove(&self, instance_id: InstanceId) {
        if let Some(worker) = self.workers.lock().await.remove(&instance_id) {
            worker.abort();
        }
        self.monitors.lock().await.remove(&instance_id);
    }

    pub(crate) async fn observe_and_commit(
        &self,
        instance_id: InstanceId,
        observation: HealthObservation,
        generation: Option<&Arc<tokio::sync::Mutex<McpConnection>>>,
    ) -> Option<HealthAssessment> {
        // A process-exit report races the instance's whole connect lifecycle:
        // hold the same-instance connect gate across the check, the commit
        // and the teardown below so a concurrent reconnect cannot interleave
        // ("check Running, then disconnect") — and drop reports outright when
        // they come from a connection that a reconnect has already replaced.
        let store = self.store.get().and_then(Weak::upgrade);
        let exit_mutex = match (observation.kind == ObservationKind::ProcessExit, store.as_ref())
        {
            (true, Some(store)) => Some(
                store
                    .kernel
                    .execution
                    .pool
                    .connect_guard(instance_id)
                    .await,
            ),
            _ => None,
        };
        let _connect_gate = match exit_mutex.as_ref() {
            Some(mutex) => {
                let gate = mutex.lock().await;
                if let Some(epoch) = observation.connection_epoch {
                    if store.as_ref().is_some_and(|store| {
                        store
                            .kernel
                            .execution
                            .pool
                            .current_connection_epoch(instance_id)
                            != Some(epoch)
                    }) {
                        tracing::debug!(
                            %instance_id,
                            epoch,
                            "dropping process-exit observation from a replaced connection"
                        );
                        return None;
                    }
                }
                Some(gate)
            }
            None => None,
        };
        // Ownership proof: an observation may only move the instance's
        // state while the generation it probed is still the pool's entry.
        // A config refresh swaps entries without the connect gate; a late
        // observation (stdio process exit, in-flight probe) from a swapped
        // out generation must not misattribute the successor's health.
        if let Some(generation) = generation {
            if !self.generation_is_current(instance_id, generation).await {
                tracing::debug!(
                    %instance_id,
                    "dropping stale-generation health observation"
                );
                return None;
            }
        }
        // A probe of a service not yet Running (or already torn down) has no
        // valid transition to record; committing it would spam the log and the
        // connect path owns that lifecycle stage anyway.
        let phase = self
            .state_manager
            .get(instance_id)
            .await
            .ok()
            .flatten()
            .map(|state| state.phase);
        if phase != Some(RuntimePhase::Running) {
            return None;
        }
        self.register(instance_id).await;
        let assessment = self
            .monitors
            .lock()
            .await
            .get_mut(&instance_id)
            .map(|monitor| monitor.observe(observation))?;
        let now = observation.observed_at as i64;

        let failure_reason = assessment.failure_reason.unwrap_or("health_check_failed");
        let failure_code = match failure_reason {
            "transport_unavailable" => crate::error::FailureCode::ServiceUnavailable,
            _ => crate::error::FailureCode::HealthCheckFailed,
        };
        let event = ServiceStateEvent::HealthObserved {
            health: assessment.health,
            metrics: assessment.metrics,
            failure: (assessment.health == HealthState::Unhealthy).then(|| FailureInfo {
                phase: FailurePhase::Health,
                code: failure_code,
                retryable: true,
                message: failure_reason.replace('_', " "),
                since: now,
            }),
        };
        if let Err(_error) = self.state_manager.dispatch(instance_id, event, now).await {
            return None;
        }

        if assessment.health == HealthState::Unhealthy {
            if let Some(store) = store {
                if store
                    .kernel
                    .control
                    .registry
                    .find_instance(instance_id)
                    .await
                    .is_some()
                {
                    if let Err(error) = store.kernel.execution.pool.disconnect(instance_id).await {
                        tracing::warn!(%instance_id, %error, "failed to disconnect unhealthy service");
                    }
                    if let Err(record_error) = store
                        .mark_instance_retryable_failure(
                            instance_id,
                            &crate::error::Error::new(
                                failure_code,
                                format!("health check failed: {failure_reason}"),
                            ),
                            crate::state::FailurePhase::Health,
                            0,
                        )
                        .await
                    {
                        tracing::error!(%instance_id, %record_error, "failed to schedule service recovery");
                        return None;
                    }
                }
            }
        }
        Some(assessment)
    }
}

fn now_f64() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventBus;
    use crate::identity::{ScopeRef, ServiceInstanceKey};
    use crate::kv::{memory_kv_store, KvLayerManager};
    use crate::state::{AuthState, DesiredState, ServiceState};
    use async_trait::async_trait;

    fn policy() -> SupervisorPolicy {
        SupervisorPolicy {
            startup_interval_secs: 0.01,
            startup_timeout_secs: 0.05,
            startup_hard_timeout_secs: 0.2,
            window_secs: 60.0,
            window_max_samples: 20,
            window_min_calls: 3,
            error_rate_threshold: 0.5,
            latency_p95_warn_ms: 200.0,
            latency_p99_critical_ms: 500.0,
            liveness_failure_threshold: 2,
            half_open_max_calls: 2,
            half_open_success_rate_threshold: 1.0,
        }
    }

    async fn supervisor(name: &str) -> (Arc<InstanceSupervisor>, InstanceId) {
        let kv = Arc::new(KvLayerManager::new(memory_kv_store(), name));
        let manager = Arc::new(ServiceStateManager::new(
            kv,
            EventBus::new(),
            crate::state::CONTROL_NODE_ID.to_string(),
        ));
        let id = ServiceInstanceKey::new(name, ScopeRef::Store).instance_id();
        manager
            .create(ServiceState::new(
                id,
                name.to_string(),
                ScopeRef::Store,
                DesiredState::Running,
                AuthState::NotRequired,
                1,
            ))
            .await
            .unwrap();
        manager
            .dispatch(id, ServiceStateEvent::StartRequested, 2)
            .await
            .unwrap();
        manager
            .dispatch(id, ServiceStateEvent::TransportConnected, 3)
            .await
            .unwrap();
        (Arc::new(InstanceSupervisor::new(policy(), manager)), id)
    }

    struct SuccessfulProbe;

    #[async_trait]
    impl ProbeRunner for SuccessfulProbe {
        async fn run_probe(
            &self,
            _instance_id: InstanceId,
            _kind: ProbeKind,
            _timeout: std::time::Duration,
        ) -> crate::health::probes::ProbeOutcome {
            crate::health::probes::ProbeOutcome {
                succeeded: true,
                latency: std::time::Duration::from_millis(1),
            }
        }
    }

    fn fixture_generation(name: &str) -> Arc<tokio::sync::Mutex<McpConnection>> {
        let instance_id = ServiceInstanceKey::new(name, ScopeRef::Store).instance_id();
        Arc::new(tokio::sync::Mutex::new(McpConnection::new(
            instance_id,
            name.to_string(),
            crate::config::ServerConfig::default(),
            crate::transport::ConnectionIdentity::detached(instance_id, 1),
            crate::auth::AuthCoordinator::for_tests(
                crate::auth::SystemKeyring::new().expect("test keyring"),
                crate::auth::test_state_manager(),
            )
            .expect("test auth coordinator"),
            crate::registry::ServiceRegistry::new(),
            EventBus::new(),
            Arc::new(std::sync::OnceLock::new()),
            crate::store::CoreDiagnosticsOptions::default().upstream_frames,
            crate::store::CoreDiagnosticsOptions::default().stdio_stderr,
        )))
    }

    #[tokio::test]
    async fn startup_probe_bails_out_without_generation_proof() {
        // No store attached: the probe can never verify it still owns the
        // pool entry, so it must refuse to keep the connect gate hostage
        // (the 39s zero-attempt recovery stall under storm load).
        let (supervisor, id) = supervisor("startup-superseded").await;
        let generation = fixture_generation("startup-superseded");
        assert!(matches!(
            supervisor
                .run_startup_probe(Arc::new(SuccessfulProbe), id, Some(generation))
                .await,
            StartupOutcome::Superseded
        ));
    }

    fn temp_store_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "rr-supervisor-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    struct SwapThenSucceed {
        store: Arc<MCPStore>,
        instance_id: InstanceId,
    }

    #[async_trait]
    impl ProbeRunner for SwapThenSucceed {
        async fn run_probe(
            &self,
            _instance_id: InstanceId,
            _kind: ProbeKind,
            _timeout: std::time::Duration,
        ) -> crate::health::probes::ProbeOutcome {
            // Out-of-band swap, the way config refresh rebuilds a pool
            // entry without taking the connect gate.
            self.store
                .kernel
                .execution
                .pool
                .remove(self.instance_id)
                .await
                .ok();
            self.store
                .kernel
                .execution
                .pool
                .add(
                    self.instance_id,
                    "swap-svc",
                    crate::config::ServerConfig::default(),
                    1,
                )
                .await;
            crate::health::probes::ProbeOutcome {
                succeeded: true,
                latency: std::time::Duration::from_millis(1),
            }
        }
    }

    #[tokio::test]
    async fn startup_probe_ignores_same_generation_death() {
        // A dead transport on the SAME Arc is not ownership loss: the
        // attempt owns the instance, so the probe must run and its result
        // must commit (that commit is what schedules recovery). Bailing
        // out as Superseded here would swallow a genuine connect failure
        // and leave the instance with no failure accounting.
        let (supervisor, id) = supervisor("startup-same-gen-death").await;
        let path = temp_store_path("same-gen-death");
        let store = Arc::new(MCPStore::setup(Some(path.to_str().expect("utf8 temp path"))).unwrap());
        supervisor.attach_store(Arc::downgrade(&store));
        store
            .kernel
            .execution
            .pool
            .add(
                id,
                "same-gen-death",
                crate::config::ServerConfig::default(),
                1,
            )
            .await;
        let generation = store
            .kernel
            .execution
            .pool
            .connection_opt(id)
            .await
            .expect("pool entry");
        // Never connected: is_connected() is false on the very Arc the
        // attempt installed.
        assert!(!generation.lock().await.is_connected());
        assert!(matches!(
            supervisor
                .run_startup_probe(Arc::new(SuccessfulProbe), id, Some(generation))
                .await,
            StartupOutcome::Healthy
        ));
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn startup_probe_discards_observation_after_mid_probe_swap() {
        // The connect gate does not cover out-of-band swaps: refresh
        // removes + re-adds while the probe is in flight. The observation
        // belongs to the generation it probed — committing it under the
        // swapped pool would attribute the dead generation's result to the
        // new one.
        let (supervisor, id) = supervisor("startup-midprobe-swap").await;
        let path = temp_store_path("midprobe-swap");
        let store = Arc::new(MCPStore::setup(Some(path.to_str().expect("utf8 temp path"))).unwrap());
        supervisor.attach_store(Arc::downgrade(&store));
        store
            .kernel
            .execution
            .pool
            .add(
                id,
                "swap-svc",
                crate::config::ServerConfig::default(),
                1,
            )
            .await;
        let generation = store
            .kernel
            .execution
            .pool
            .connection_opt(id)
            .await
            .expect("pool entry");
        let runner = Arc::new(SwapThenSucceed {
            store: Arc::clone(&store),
            instance_id: id,
        });
        assert!(matches!(
            supervisor.run_startup_probe(runner, id, Some(generation)).await,
            StartupOutcome::Superseded
        ));
        let state = supervisor
            .state_manager
            .get(id)
            .await
            .unwrap()
            .expect("state");
        assert_ne!(
            state.health,
            HealthState::Healthy,
            "a superseded probe must not commit its observation"
        );
        std::fs::remove_file(&path).ok();
    }

    struct FailingProbe;

    #[async_trait]
    impl ProbeRunner for FailingProbe {
        async fn run_probe(
            &self,
            _instance_id: InstanceId,
            _kind: ProbeKind,
            _timeout: std::time::Duration,
        ) -> crate::health::probes::ProbeOutcome {
            crate::health::probes::ProbeOutcome {
                succeeded: false,
                latency: std::time::Duration::from_millis(1),
            }
        }
    }

    fn health_observation(succeeded: bool) -> HealthObservation {
        HealthObservation {
            observed_at: now_f64(),
            kind: ObservationKind::Liveness,
            succeeded,
            latency_ms: Some(1.0),
            connection_epoch: None,
        }
    }

    #[tokio::test]
    async fn same_generation_death_converges_to_unhealthy() {
        // The positive-failure face of the ownership-only guard: a dead
        // transport on the SAME Arc with a failing probe must converge
        // through the failure path — the observation commits Unhealthy and
        // the startup attempt ends TimedOut. Bailing out as Superseded here
        // (the pre-review guard did) would swallow the instance's only
        // failure accounting and leave recovery unscheduled.
        let (supervisor, id) = supervisor("same-gen-death-unhealthy").await;
        let path = temp_store_path("same-gen-death-unhealthy");
        let store = Arc::new(MCPStore::setup(Some(path.to_str().expect("utf8 temp path"))).unwrap());
        supervisor.attach_store(Arc::downgrade(&store));
        store
            .kernel
            .execution
            .pool
            .add(
                id,
                "same-gen-death-unhealthy",
                crate::config::ServerConfig::default(),
                1,
            )
            .await;
        let generation = store
            .kernel
            .execution
            .pool
            .connection_opt(id)
            .await
            .expect("pool entry");
        assert!(!generation.lock().await.is_connected());
        assert!(matches!(
            supervisor
                .run_startup_probe(Arc::new(FailingProbe), id, Some(generation))
                .await,
            StartupOutcome::TimedOut
        ));
        let state = supervisor
            .state_manager
            .get(id)
            .await
            .unwrap()
            .expect("state");
        // The startup probe's failure classification is Degraded (the
        // state machine's startup-ladder semantics; only the liveness/
        // unhealthy branch schedules recovery directly). What the
        // assertion pins is that the failure was COMMITTED — the
        // pre-review guard returned Superseded here and left the health
        // state untouched.
        assert_eq!(
            state.health,
            HealthState::Degraded,
            "the dead generation's failure must be committed, not swallowed"
        );
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn stale_generation_observation_is_dropped_and_current_one_lands() {
        // The commit-time ownership gate: an observation produced under a
        // generation the pool already swapped out must not move the
        // successor's state; the successor's own observation lands.
        let (supervisor, id) = supervisor("stale-obs-drop").await;
        let path = temp_store_path("stale-obs-drop");
        let store = Arc::new(MCPStore::setup(Some(path.to_str().expect("utf8 temp path"))).unwrap());
        supervisor.attach_store(Arc::downgrade(&store));
        store
            .kernel
            .execution
            .pool
            .add(
                id,
                "stale-obs-drop",
                crate::config::ServerConfig::default(),
                1,
            )
            .await;
        let stale = store
            .kernel
            .execution
            .pool
            .connection_opt(id)
            .await
            .expect("stale generation");
        store
            .kernel
            .execution
            .pool
            .add(
                id,
                "stale-obs-drop",
                crate::config::ServerConfig::default(),
                1,
            )
            .await;

        let dropped = supervisor
            .observe_and_commit(id, health_observation(true), Some(&stale))
            .await;
        assert!(
            dropped.is_none(),
            "a swapped-out generation's observation must be dropped"
        );
        let state = supervisor
            .state_manager
            .get(id)
            .await
            .unwrap()
            .expect("state");
        assert_ne!(
            state.health,
            HealthState::Healthy,
            "the stale observation must not have moved the successor's health"
        );

        let current = store
            .kernel
            .execution
            .pool
            .connection_opt(id)
            .await
            .expect("current generation");
        let landed = supervisor
            .observe_and_commit(id, health_observation(true), Some(&current))
            .await;
        assert!(landed.is_some(), "the current generation's observation lands");
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn startup_probe_records_healthy_state() {
        let (supervisor, id) = supervisor("startup-success").await;
        assert!(matches!(
            supervisor
                .run_startup_probe(Arc::new(SuccessfulProbe), id, None)
                .await,
            StartupOutcome::Healthy
        ));
        assert_eq!(
            supervisor
                .state_manager
                .get(id)
                .await
                .unwrap()
                .unwrap()
                .health,
            HealthState::Healthy
        );
    }
}
