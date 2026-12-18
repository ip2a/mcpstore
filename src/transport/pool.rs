use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::RwLock;

use crate::health::supervisor::InstanceSupervisor;
use crate::kv::KvLayerManager;

use crate::auth::AuthCoordinator;
use crate::config::ServerConfig;
use crate::error::Result;
use crate::error::{Error, FailureCode};
use crate::events::EventBus;
use crate::identity::InstanceId;
use crate::registry::ServiceRegistry;
use crate::store::{CoreFrameCaptureOptions, CoreStdioStderrOptions};
use crate::transport::client::McpConnection;
use crate::transport::{
    DiscoveredPrompt, DiscoveredResource, DiscoveredResourceTemplate, DiscoveredTool,
    McpCompletion, McpCompletionRequest, McpExecutionOptions, McpServerMetadata, McpTask,
    McpTaskRecord, McpToolExecution, McpToolExecutionHandle, TaskStateStore, ToolCallResult,
};

/// Concurrent connect critical sections allowed to drain at once. Sized for
/// a 26-service batch boot: wide enough to keep handshakes overlapping,
/// narrow enough that child-process spawns and remote handshakes never
/// stampede the machine (R3: 26 parallel connects starved 10 services into
/// a silent, unlogged hang).
pub(crate) const CONNECT_MAX_PARALLEL: usize = 4;

/// The identity a stdio launch reports its process exit against. One value
/// per REAL process start: every spawn of the entry's connection allocates a
/// fresh epoch (handshake fallback included), so a late exit report from a
/// dead attempt can never be attributed to — and tear down — the process
/// that actually succeeded.
#[derive(Clone)]
pub(crate) struct ConnectionIdentity {
    epochs: Arc<std::sync::Mutex<HashMap<InstanceId, u64>>>,
    seq: Arc<std::sync::atomic::AtomicU64>,
    instance_id: InstanceId,
}

impl ConnectionIdentity {
    pub(crate) fn shared(
        epochs: Arc<std::sync::Mutex<HashMap<InstanceId, u64>>>,
        seq: Arc<std::sync::atomic::AtomicU64>,
        instance_id: InstanceId,
    ) -> Self {
        Self {
            epochs,
            seq,
            instance_id,
        }
    }

    /// Allocate the identity for the next process this entry spawns and make
    /// it the entry's current generation. Called before each real spawn —
    /// never on the reuse path.
    pub(crate) fn begin_process(&self) -> u64 {
        let epoch = self
            .seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        self.epochs
            .lock()
            .unwrap()
            .insert(self.instance_id, epoch);
        epoch
    }

    /// A standalone identity for protocol-level tests that never touch a
    /// pool. `seq` starts AT `epoch`, so the first `begin_process` on it
    /// hands out `epoch + 1`; no map entry is re-pointed until then.
    #[cfg(test)]
    pub(crate) fn detached(instance_id: InstanceId, epoch: u64) -> Self {
        Self {
            epochs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            seq: Arc::new(std::sync::atomic::AtomicU64::new(epoch)),
            instance_id,
        }
    }
}

pub struct ConnectionPool {
    /// One mutex per connection: transport-level awaits (connect, disconnect,
    /// ping) must never serialize unrelated instances. The map lock is only
    /// held to clone or swap entries, never across an await on a connection.
    connections: Arc<RwLock<HashMap<InstanceId, Arc<tokio::sync::Mutex<McpConnection>>>>>,
    /// Per-instance in-flight connect gates. connect_service_internal holds
    /// the gate across its remove/add/connect span, so concurrent "connect
    /// the same instance" requests (parallel gateway mount builds, panel
    /// retries, OAuth callbacks) coalesce into one transport instead of
    /// trampling each other's pool entries. The map lock is std and never
    /// held across an await.
    connect_guards: Arc<std::sync::Mutex<HashMap<InstanceId, Arc<tokio::sync::Mutex<()>>>>>,
    /// Monotonic attempt slot per instance. A connect span claims its number
    /// right after acquiring the same-instance gate; the hard-timeout
    /// cleanup later compares its attempt's number against the current one,
    /// so a queued-only timeout (never claimed: slot 0) and a superseded
    /// attempt (a newer span claimed after it) write nothing.
    connect_attempts: Arc<std::sync::Mutex<HashMap<InstanceId, u64>>>,
    /// Connection generation per instance, bumped on every `add`. It is the
    /// identity a spawned stdio watcher reports its process exit against:
    /// a late exit observation from a replaced connection is dropped by
    /// generation comparison instead of tearing down its successor.
    connection_epochs: Arc<std::sync::Mutex<HashMap<InstanceId, u64>>>,
    /// The attempt that installed each instance's current pool entry,
    /// stamped by `add`. A hard-timeout boundary removes an entry only when
    /// BOTH the generation and this owner-attempt name its own install:
    /// the boundary reads the epoch after its liveness probe, so the epoch
    /// it carries can already be a successor's brand-new generation, and
    /// only the attempt stamp separates the boundary's own entry from it.
    entry_attempts: Arc<std::sync::Mutex<HashMap<InstanceId, u64>>>,
    connection_seq: Arc<std::sync::atomic::AtomicU64>,
    /// The connection generation whose connect span committed (registry,
    /// projections, local ownership all written). A committed generation is
    /// the only one a hard-timeout cleanup spares and a fast reuse path
    /// accepts — the state machine's tool-sync status churns during
    /// ordinary refreshes and must not decide this.
    committed_epochs: Arc<std::sync::Mutex<HashMap<InstanceId, u64>>>,
    /// Bounds connect critical sections draining at once. A 26-service
    /// parallel batch boot must drain as a bounded queue, not stampede the
    /// machine with concurrent child-process spawns and handshakes.
    connect_window: Arc<tokio::sync::Semaphore>,
    /// This store's KV namespace: the discriminator test-only transport
    /// faults are scoped by (two stores can host colliding instance ids).
    injection_scope: u64,
    resource_subscriptions: Arc<RwLock<HashMap<InstanceId, HashSet<String>>>>,
    auth_coordinator: AuthCoordinator,
    registry: ServiceRegistry,
    event_bus: EventBus,
    task_state: TaskStateStore,
    supervisor: Arc<Mutex<Option<Arc<InstanceSupervisor>>>>,
    stdio_stderr: CoreStdioStderrOptions,
    upstream_frames: CoreFrameCaptureOptions,
    /// Frame-telemetry sink. None until the host attaches one; read lazily at
    /// connect time so late attachment still covers the next connection.
    frame_telemetry: Arc<std::sync::OnceLock<Option<Arc<dyn crate::telemetry::FrameTelemetry>>>>,
    /// Query-time CPU/RSS sampler for stdio service process trees. Shared by
    /// clones so CPU deltas stay continuous across callers.
    process_monitor: Arc<crate::health::process_monitor::ProcessResourceMonitor>,
}

impl Clone for ConnectionPool {
    fn clone(&self) -> Self {
        Self {
            connections: Arc::clone(&self.connections),
            connect_guards: Arc::clone(&self.connect_guards),
            connect_attempts: Arc::clone(&self.connect_attempts),
            connection_epochs: Arc::clone(&self.connection_epochs),
            entry_attempts: Arc::clone(&self.entry_attempts),
            connection_seq: Arc::clone(&self.connection_seq),
            committed_epochs: Arc::clone(&self.committed_epochs),
            connect_window: Arc::clone(&self.connect_window),
            injection_scope: self.injection_scope,
            resource_subscriptions: Arc::clone(&self.resource_subscriptions),
            auth_coordinator: self.auth_coordinator.clone(),
            registry: self.registry.clone(),
            event_bus: self.event_bus.clone(),
            task_state: self.task_state.clone(),
            supervisor: Arc::clone(&self.supervisor),
            stdio_stderr: self.stdio_stderr.clone(),
            upstream_frames: self.upstream_frames.clone(),
            frame_telemetry: Arc::clone(&self.frame_telemetry),
            process_monitor: Arc::clone(&self.process_monitor),
        }
    }
}

impl ConnectionPool {
    pub fn new(
        auth_coordinator: AuthCoordinator,
        registry: ServiceRegistry,
        event_bus: EventBus,
        kv: Arc<KvLayerManager>,
        stdio_stderr: CoreStdioStderrOptions,
        upstream_frames: CoreFrameCaptureOptions,
    ) -> Self {
        Self {
            connections: Arc::new(RwLock::new(HashMap::new())),
            connect_guards: Arc::new(std::sync::Mutex::new(HashMap::new())),
            connect_attempts: Arc::new(std::sync::Mutex::new(HashMap::new())),
            connection_epochs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            entry_attempts: Arc::new(std::sync::Mutex::new(HashMap::new())),
            connection_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            committed_epochs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            connect_window: Arc::new(tokio::sync::Semaphore::const_new(CONNECT_MAX_PARALLEL)),
            resource_subscriptions: Arc::new(RwLock::new(HashMap::new())),
            injection_scope: kv.injection_scope(),
            auth_coordinator,
            registry,
            event_bus,
            task_state: TaskStateStore::new(kv),
            supervisor: Arc::new(Mutex::new(None)),
            stdio_stderr,
            upstream_frames,
            frame_telemetry: Arc::new(std::sync::OnceLock::new()),
            process_monitor: Arc::new(
                crate::health::process_monitor::ProcessResourceMonitor::default(),
            ),
        }
    }

    /// The storm-control window: bounds how many connect critical sections
    /// drain at once (see CONNECT_MAX_PARALLEL).
    pub(crate) fn connect_window(&self) -> Arc<tokio::sync::Semaphore> {
        Arc::clone(&self.connect_window)
    }

    pub(crate) fn attach_supervisor(&self, supervisor: Arc<InstanceSupervisor>) {
        *self.supervisor.lock().unwrap() = Some(supervisor);
    }

    /// The connect gate for one instance (created on first use). The returned
    /// mutex is the serialization point for same-instance connect attempts.
    pub(crate) async fn connect_guard(
        &self,
        instance_id: InstanceId,
    ) -> Arc<tokio::sync::Mutex<()>> {
        self.connect_guards
            .lock()
            .unwrap()
            .entry(instance_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Claim the next attempt number for one instance. Called by a connect
    /// span right after it acquires the same-instance gate — the claim is
    /// what makes the attempt the current owner of the instance's state.
    /// `floor` is the attempt number the persisted state already follows
    /// (it survives a reload that resets this in-process counter): the
    /// claim never re-issues a number the state has already followed, or
    /// the state machine would refuse this attempt's verdict as stale.
    pub(crate) fn claim_connect_attempt(&self, instance_id: InstanceId, floor: u64) -> u64 {
        let mut attempts = self.connect_attempts.lock().unwrap();
        let entry = attempts.entry(instance_id).or_insert(floor);
        if *entry < floor {
            *entry = floor;
        }
        *entry = entry.saturating_add(1);
        *entry
    }

    /// The attempt number currently owning the instance (0 = never claimed).
    pub(crate) fn connect_attempt(&self, instance_id: InstanceId) -> u64 {
        self.connect_attempts
            .lock()
            .unwrap()
            .get(&instance_id)
            .copied()
            .unwrap_or(0)
    }

    /// Next connection generation. Every `add` hands one to the new
    /// connection; stdio watchers carry it so a late process-exit report
    /// can be attributed to the connection it belonged to.
    pub(crate) fn next_connection_epoch(&self) -> u64 {
        self.connection_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }

    /// The generation of the instance's current pool entry, `None` when the
    /// instance has no entry.
    pub(crate) fn current_connection_epoch(&self, instance_id: InstanceId) -> Option<u64> {
        self.connection_epochs
            .lock()
            .unwrap()
            .get(&instance_id)
            .copied()
    }

    /// The attempt that installed the instance's current pool entry, `None`
    /// when the instance has no entry. A hard-timeout removal proves the
    /// entry is ITS OWN by epoch AND attempt: an epoch alone can name a
    /// successor's brand-new generation that replaced this attempt's entry
    /// while the boundary was still probing liveness.
    pub(crate) fn current_entry_attempt(&self, instance_id: InstanceId) -> Option<u64> {
        self.entry_attempts
            .lock()
            .unwrap()
            .get(&instance_id)
            .copied()
    }

    /// Stamp the instance's current connection generation as fully
    /// committed. Called by the connect span after every commit step is
    /// durably written and before the success is published to the state
    /// machine — the commit fact the cleanup and reuse gates consult.
    pub(crate) fn mark_connection_committed(&self, instance_id: InstanceId) {
        if let Some(epoch) = self.current_connection_epoch(instance_id) {
            self.committed_epochs
                .lock()
                .unwrap()
                .insert(instance_id, epoch);
        }
    }

    /// True when the current pool entry is the connection whose span
    /// completed every commit step. False for a replaced connection, a
    /// removed entry, and a half-built entry whose span was cancelled
    /// before the commit point.
    pub(crate) fn connection_committed(&self, instance_id: InstanceId) -> bool {
        let committed = self.committed_epochs.lock().unwrap().get(&instance_id).copied();
        committed.is_some() && committed == self.current_connection_epoch(instance_id)
    }

    /// Attach the frame-telemetry sink (host opts in; SDK default = off).
    /// Idempotent: the first attach wins.
    pub(crate) fn attach_frame_telemetry(
        &self,
        sink: Option<Arc<dyn crate::telemetry::FrameTelemetry>>,
    ) {
        let _ = self.frame_telemetry.set(sink);
    }

    pub(crate) fn frame_telemetry(&self) -> Option<Arc<dyn crate::telemetry::FrameTelemetry>> {
        self.frame_telemetry.get().and_then(|slot| slot.clone())
    }

    /// `service_name` labels the connection in logs, errors, events, and
    /// frame telemetry, where an instance id means nothing to a reader.
    /// `owning_attempt` stamps the entry with the connect span (or config
    /// reload) that installed it — the second fact a hard-timeout boundary
    /// needs to prove a removal targets its own entry, not a successor's.
    pub async fn add(
        &self,
        instance_id: InstanceId,
        service_name: &str,
        config: ServerConfig,
        owning_attempt: u64,
    ) {
        let epoch = self.next_connection_epoch();
        self.connection_epochs
            .lock()
            .unwrap()
            .insert(instance_id, epoch);
        self.entry_attempts
            .lock()
            .unwrap()
            .insert(instance_id, owning_attempt);
        let conn = McpConnection::new(
            instance_id,
            service_name.to_string(),
            config,
            ConnectionIdentity::shared(
                Arc::clone(&self.connection_epochs),
                Arc::clone(&self.connection_seq),
                instance_id,
            ),
            self.auth_coordinator.clone(),
            self.registry.clone(),
            self.event_bus.clone(),
            Arc::clone(&self.frame_telemetry),
            self.upstream_frames.clone(),
            self.stdio_stderr.clone(),
        );
        self.connections
            .write()
            .await
            .insert(instance_id, Arc::new(tokio::sync::Mutex::new(conn)));
    }

    /// Clone the connection entry without holding the map lock across any
    /// subsequent await on the connection itself. The map lock is only ever
    /// held to clone or swap entries, so awaiting it is bounded.
    async fn connection(
        &self,
        instance_id: InstanceId,
    ) -> Result<Arc<tokio::sync::Mutex<McpConnection>>> {
        self.connection_opt(instance_id).await.ok_or_else(|| {
            Error::new(
                FailureCode::NotConnected,
                format!("Service instance not found: {instance_id}"),
            )
        })
    }

    async fn connection_opt(
        &self,
        instance_id: InstanceId,
    ) -> Option<Arc<tokio::sync::Mutex<McpConnection>>> {
        self.connections.read().await.get(&instance_id).cloned()
    }

    /// The public connect: connect an instance by identity alone. The pool
    /// owns the launches this call starts — their receipts settle before
    /// the result returns (unclaimed leftovers on success, everything on
    /// failure), and a disposal anomaly is logged, never silent.
    ///
    /// # Examples
    ///
    /// External callers never pass launch bookkeeping:
    ///
    /// ```no_run
    /// # use mcpstore::{ConnectionPool, ServiceInstanceKey, ScopeRef};
    /// # async fn demo(pool: ConnectionPool) -> mcpstore::error::Result<()> {
    /// let instance = ServiceInstanceKey::new("demo", ScopeRef::Store).instance_id();
    /// pool.connect(instance).await
    /// # }
    /// ```
    pub async fn connect(&self, instance_id: InstanceId) -> Result<()> {
        let launches = crate::transport::LaunchReceipts::default();
        let result = self.connect_with_launches(instance_id, &launches).await;
        // Settle what this entry started: unclaimed leftovers when the
        // connect succeeded (the claimed winner belongs to the live
        // connection), every launch when it failed.
        let outcomes = if result.is_ok() {
            launches
                .settle_unclaimed(std::time::Instant::now() + std::time::Duration::from_secs(3))
                .await
        } else {
            launches
                .settle_all(std::time::Instant::now() + std::time::Duration::from_secs(3))
                .await
        };
        for (launch, epoch, outcome) in outcomes {
            if let crate::transport::LaunchOutcome::Failed(detail) = outcome {
                tracing::error!(
                    %instance_id,
                    launch,
                    epoch,
                    %detail,
                    "[POOL] launch disposal failed under the public connect entry"
                );
            }
        }
        result
    }

    /// The attributed connect: the caller brings the attempt's receipts so
    /// a budget boundary can settle exactly this attempt's launches.
    pub(crate) async fn connect_with_launches(
        &self,
        instance_id: InstanceId,
        launches: &crate::transport::LaunchReceipts,
    ) -> Result<()> {
        let supervisor = self.supervisor.lock().unwrap().clone();
        let subscriptions = self
            .resource_subscriptions
            .read()
            .await
            .get(&instance_id)
            .cloned()
            .unwrap_or_default();
        let connected = {
            let conn = self.connection(instance_id).await?;
            let mut conn = conn.lock().await;
            if conn.is_connected() {
                true
            } else {
                conn.connect(supervisor, launches, self.injection_scope).await?;
                if let Err(error) = conn.refresh_subscription(&subscriptions).await {
                    // The handshake landed but the entry never became usable:
                    // a half-connected generation must not survive as a
                    // reusable fast path — the next caller would skip the
                    // step that just failed. Take the generation down so
                    // the caller's retry redoes every step, including this
                    // one.
                    conn.disconnect().await.ok();
                    return Err(error);
                }
                false
            }
        };
        if !connected {
            self.recover_tasks(instance_id).await;
        }
        Ok(())
    }

    pub async fn disconnect(&self, instance_id: InstanceId) -> Result<()> {
        // Transport deactivation revokes the commit stamp: a disconnected
        // entry is not a fully-started connection. The stamp surviving here
        // exempted a LATER attempt's hard-timeout cleanup from recording the
        // failure and tearing the entry down — the instance was left stuck in
        // Starting behind a commit fact that no longer had a live transport.
        self.committed_epochs.lock().unwrap().remove(&instance_id);
        if let Some(conn) = self.connection_opt(instance_id).await {
            conn.lock().await.disconnect().await?;
        }
        self.mark_tasks_disconnected(instance_id, "connection closed")
            .await
    }

    pub async fn remove(&self, instance_id: InstanceId) -> Result<()> {
        let conn = self.connections.write().await.remove(&instance_id);
        self.connection_epochs.lock().unwrap().remove(&instance_id);
        self.entry_attempts.lock().unwrap().remove(&instance_id);
        self.committed_epochs.lock().unwrap().remove(&instance_id);
        if let Some(conn) = conn {
            conn.lock().await.disconnect().await.ok();
        }
        self.mark_tasks_disconnected(instance_id, "connection removed")
            .await
    }

    /// Remove the instance's entry only while it is still the connection
    /// generation `expected_epoch`, installed by `expected_attempt` or an
    /// OLDER, already-finished attempt. A hard-timeout boundary
    /// adjudicates on facts it read moments earlier; a successor may claim
    /// and connect in the window between that adjudication and the
    /// teardown, and a removal by instance would kill the successor's
    /// just-built connection and revoke its commit stamp. The generation
    /// check alone is not enough: the boundary reads the epoch AFTER its
    /// liveness probe, so the epoch it carries can already be the
    /// successor's brand-new generation — matching it would kill a Ready
    /// successor. The attempt stamp closes that window: the removal
    /// withdraws whenever the entry's stamp names a NEWER attempt than the
    /// boundary's own claim (a successor's install is never reapable),
    /// and proceeds for the boundary's own install or an older attempt's
    /// dead residue — same-instance spans serialize under the connect
    /// gate, so an older stamp's installer has already finished. The
    /// checks run inside the write guard, atomic with `add`'s
    /// stamp-then-insert sequence: once a successor's stamp is visible,
    /// this removal withdraws and the entry is left to its real owner.
    /// Returns whether this call removed an entry.
    pub(crate) async fn remove_if_current_generation_is(
        &self,
        instance_id: InstanceId,
        expected_epoch: u64,
        expected_attempt: u64,
    ) -> bool {
        let removed = {
            let mut entries = self.connections.write().await;
            let current = self
                .connection_epochs
                .lock()
                .unwrap()
                .get(&instance_id)
                .copied();
            let owner = self
                .entry_attempts
                .lock()
                .unwrap()
                .get(&instance_id)
                .copied();
            // Removable = the current generation AND an owner this
            // boundary may reap (its own install or an older finished
            // attempt's). A missing stamp withdraws: every real install
            // stamps, so an unstamped entry is not provably reapable.
            let removable = match (current, owner) {
                (Some(epoch), Some(stamp)) => {
                    epoch == expected_epoch && stamp <= expected_attempt
                }
                _ => false,
            };
            if removable {
                entries
                    .remove(&instance_id)
                    .map(|conn| (conn, owner.expect("a removable entry always carries its stamp")))
            } else {
                None
            }
        };
        // Clear the generation facts ONLY when this call actually removed
        // the entry — a withdrawn removal owns nothing, and its expected
        // epoch can already name the successor's facts (the epoch matches,
        // the attempt does not). Even on a successful removal the clears
        // stay keyed by the removed entry's own values: a successor that
        // stamped a newer generation while we awaited the guard must
        // survive.
        let removed_any = removed.is_some();
        if let Some((conn, owner)) = removed {
            {
                let mut epochs = self.connection_epochs.lock().unwrap();
                if epochs.get(&instance_id).copied() == Some(expected_epoch) {
                    epochs.remove(&instance_id);
                }
                let mut attempts = self.entry_attempts.lock().unwrap();
                if attempts.get(&instance_id).copied() == Some(owner) {
                    attempts.remove(&instance_id);
                }
                let mut committed = self.committed_epochs.lock().unwrap();
                if committed.get(&instance_id).copied() == Some(expected_epoch) {
                    committed.remove(&instance_id);
                }
            }
            conn.lock().await.disconnect().await.ok();
        }
        if removed_any {
            // The entry is already gone; task-map marks are advisory at
            // this point and cannot fail the removal itself.
            self.mark_tasks_disconnected(instance_id, "connection removed")
                .await
                .ok();
        }
        removed_any
    }

    pub async fn clear(&self) {
        let instance_ids: Vec<InstanceId> = self.connections.read().await.keys().copied().collect();
        for instance_id in instance_ids {
            self.remove(instance_id).await.ok();
        }
        self.resource_subscriptions.write().await.clear();
    }

    pub async fn instance_ids(&self) -> HashSet<InstanceId> {
        self.connections.read().await.keys().copied().collect()
    }

    pub async fn contains(&self, instance_id: InstanceId) -> bool {
        self.connections.read().await.contains_key(&instance_id)
    }

    pub async fn start_task_tool_execution(
        &self,
        instance_id: InstanceId,
        tool_name: &str,
        args: serde_json::Value,
        meta: Option<rmcp::model::RequestMetaObject>,
        options: McpExecutionOptions,
    ) -> Result<McpToolExecutionHandle> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        conn.start_tool_task(tool_name, args, meta, options).await
    }

    pub async fn call_tool_task(
        &self,
        instance_id: InstanceId,
        tool_name: &str,
        args: serde_json::Value,
    ) -> Result<McpToolExecution> {
        let execution = self
            .start_task_tool_execution(
                instance_id,
                tool_name,
                args,
                None,
                McpExecutionOptions::default(),
            )
            .await?
            .wait()
            .await?;
        if let McpToolExecution::Task { task } = &execution {
            self.observe_task(instance_id, task.clone(), Some(tool_name))
                .await?;
        }
        Ok(execution)
    }

    pub async fn list_tasks(&self, instance_id: InstanceId) -> Result<Vec<McpTask>> {
        Ok(self
            .list_task_records(instance_id)
            .await?
            .into_iter()
            .map(|record| record.task)
            .collect())
    }

    pub async fn get_task(&self, instance_id: InstanceId, task_id: &str) -> Result<McpTask> {
        let task = {
            let conn = self.connection(instance_id).await?;
            let conn = conn.lock().await;
            conn.get_task(task_id).await?
        };
        self.observe_task(instance_id, task.clone(), None).await?;
        Ok(task)
    }

    pub async fn get_task_result(
        &self,
        instance_id: InstanceId,
        task_id: &str,
    ) -> Result<serde_json::Value> {
        let result = {
            let conn = self.connection(instance_id).await?;
            let conn = conn.lock().await;
            conn.get_task_result(task_id).await
        };
        if let Err(error) = &result {
            self.record_task_error(instance_id, task_id, error).await;
        }
        result
    }

    pub async fn cancel_task(&self, instance_id: InstanceId, task_id: &str) -> Result<()> {
        let result = {
            let conn = self.connection(instance_id).await?;
            let conn = conn.lock().await;
            conn.cancel_task(task_id).await
        };
        if let Err(error) = &result {
            self.record_task_error(instance_id, task_id, error).await;
        }
        result
    }

    pub async fn list_task_records(&self, instance_id: InstanceId) -> Result<Vec<McpTaskRecord>> {
        self.task_state
            .list(instance_id)
            .await
            .map_err(|error| Error::new(FailureCode::TaskStateFailed, error.to_string()))
    }

    pub async fn get_task_record(
        &self,
        instance_id: InstanceId,
        task_id: &str,
    ) -> Result<Option<McpTaskRecord>> {
        self.task_state
            .get(instance_id, task_id)
            .await
            .map_err(|error| Error::new(FailureCode::TaskStateFailed, error.to_string()))
    }

    pub async fn list_tools(&self, instance_id: InstanceId) -> Result<Vec<DiscoveredTool>> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        conn.list_tools().await
    }

    pub async fn open_elicitation_session(
        &self,
        instance_id: InstanceId,
        options: crate::transport::McpElicitationSessionOptions,
    ) -> Result<Option<crate::transport::McpElicitationSession>> {
        let Some(conn) = self.connection_opt(instance_id).await else {
            return Ok(None);
        };
        let conn = conn.lock().await;
        conn.open_elicitation_session(options).map(Some)
    }

    pub async fn start_tool_execution(
        &self,
        instance_id: InstanceId,
        tool_name: &str,
        args: serde_json::Value,
        meta: Option<rmcp::model::RequestMetaObject>,
        options: McpExecutionOptions,
    ) -> Result<McpToolExecutionHandle> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        conn.start_tool_call(tool_name, args, meta, options).await
    }

    pub async fn call_tool(
        &self,
        instance_id: InstanceId,
        tool_name: &str,
        args: serde_json::Value,
    ) -> Result<ToolCallResult> {
        match self
            .start_tool_execution(
                instance_id,
                tool_name,
                args,
                None,
                McpExecutionOptions::default(),
            )
            .await?
            .wait()
            .await?
        {
            McpToolExecution::Immediate { result } => Ok(result),
            McpToolExecution::Task { .. } => Err(Error::new(
                FailureCode::ToolFailed,
                "tool call unexpectedly returned a task",
            )),
        }
    }

    pub async fn list_resources(&self, instance_id: InstanceId) -> Result<Vec<DiscoveredResource>> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        conn.list_resources().await
    }

    pub async fn list_resource_templates(
        &self,
        instance_id: InstanceId,
    ) -> Result<Vec<DiscoveredResourceTemplate>> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        conn.list_resource_templates().await
    }

    pub async fn read_resource(
        &self,
        instance_id: InstanceId,
        uri: &str,
    ) -> Result<serde_json::Value> {
        self.read_resource_traced(instance_id, uri, None).await
    }

    pub(crate) async fn read_resource_traced(
        &self,
        instance_id: InstanceId,
        uri: &str,
        trace: Option<Arc<crate::telemetry::CallTrace>>,
    ) -> Result<serde_json::Value> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        conn.read_resource_traced(uri, trace).await
    }

    pub async fn list_prompts(&self, instance_id: InstanceId) -> Result<Vec<DiscoveredPrompt>> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        conn.list_prompts().await
    }

    pub async fn get_prompt(
        &self,
        instance_id: InstanceId,
        prompt_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.get_prompt_traced(instance_id, prompt_name, arguments, None)
            .await
    }

    pub(crate) async fn get_prompt_traced(
        &self,
        instance_id: InstanceId,
        prompt_name: &str,
        arguments: serde_json::Value,
        trace: Option<Arc<crate::telemetry::CallTrace>>,
    ) -> Result<serde_json::Value> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        conn.get_prompt_traced(prompt_name, arguments, trace).await
    }

    pub async fn server_metadata(
        &self,
        instance_id: InstanceId,
    ) -> Result<Option<McpServerMetadata>> {
        let Some(conn) = self.connection_opt(instance_id).await else {
            return Ok(None);
        };
        let conn = conn.lock().await;
        Self::connected_metadata(&conn)
    }

    /// Same, but never waits for the connection. A connect holds it for the
    /// whole handshake, and a read view (the service list) must answer while
    /// another instance is still connecting — or one hanging connect blanks
    /// the panel for the whole connect timeout. `None` also while the
    /// connection is busy; the read after the handshake carries the metadata.
    pub async fn server_metadata_without_waiting(
        &self,
        instance_id: InstanceId,
    ) -> Result<Option<McpServerMetadata>> {
        let Some(conn) = self.connection_opt(instance_id).await else {
            return Ok(None);
        };
        let Ok(conn) = conn.try_lock() else {
            return Ok(None);
        };
        Self::connected_metadata(&conn)
    }

    fn connected_metadata(conn: &McpConnection) -> Result<Option<McpServerMetadata>> {
        if !conn.is_connected() {
            return Ok(None);
        }
        conn.server_metadata().map(Some)
    }

    pub async fn complete(
        &self,
        instance_id: InstanceId,
        request: McpCompletionRequest,
    ) -> Result<McpCompletion> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        conn.complete(request).await
    }

    pub async fn subscribe_resource(&self, instance_id: InstanceId, uri: &str) -> Result<()> {
        let subscriptions = {
            let mut subscriptions = self.resource_subscriptions.write().await;
            let uris = subscriptions.entry(instance_id).or_default();
            uris.insert(uri.to_string());
            uris.clone()
        };
        let conn = self.connection(instance_id).await?;
        let mut conn = conn.lock().await;
        conn.refresh_subscription(&subscriptions).await
    }

    pub async fn unsubscribe_resource(&self, instance_id: InstanceId, uri: &str) -> Result<()> {
        let subscriptions = {
            let mut subscriptions = self.resource_subscriptions.write().await;
            let mut remaining = HashSet::new();
            if let Some(uris) = subscriptions.get_mut(&instance_id) {
                uris.remove(uri);
                remaining.clone_from(uris);
                if uris.is_empty() {
                    subscriptions.remove(&instance_id);
                }
            }
            remaining
        };
        let conn = self.connection(instance_id).await?;
        let mut conn = conn.lock().await;
        conn.refresh_subscription(&subscriptions).await
    }

    pub async fn ping(&self, instance_id: InstanceId, timeout: std::time::Duration) -> Result<()> {
        self.ping_elapsed(instance_id, timeout).await.map(|_| ())
    }

    /// Ping with the latency measured at the transport request itself:
    /// waiting for the connection mutex (e.g. behind a slow tool call) is
    /// queueing, not server latency, and must not pollute health windows.
    pub async fn ping_elapsed(
        &self,
        instance_id: InstanceId,
        timeout: std::time::Duration,
    ) -> Result<std::time::Duration> {
        let conn = self.connection(instance_id).await?;
        let conn = conn.lock().await;
        let started = std::time::Instant::now();
        conn.ping(timeout).await?;
        Ok(started.elapsed())
    }

    /// The raw connection handle for tests that need to observe the mutex
    /// itself (e.g. asserting a handshake currently holds it).
    #[cfg(test)]
    pub(crate) async fn connection_mutex_for_test(
        &self,
        instance_id: InstanceId,
    ) -> Option<Arc<tokio::sync::Mutex<McpConnection>>> {
        self.connection_opt(instance_id).await
    }

    pub async fn is_connected(&self, instance_id: InstanceId) -> bool {
        match self.connection_opt(instance_id).await {
            Some(conn) => conn.lock().await.is_connected(),
            None => false,
        }
    }

    /// Non-blocking variant for connect fast paths. A connection mutex held
    /// by an in-flight handshake means the entry is not reusable right now;
    /// waiting on it here would stall the caller before its connect budget
    /// even starts. The caller falls through to the gate-serialized connect
    /// span, whose whole wait — including this one — the budget covers.
    pub async fn is_connected_without_waiting(&self, instance_id: InstanceId) -> bool {
        match self.connection_opt(instance_id).await {
            Some(conn) => {
                let Ok(conn) = conn.try_lock() else {
                    return false;
                };
                conn.is_connected()
            }
            None => false,
        }
    }

    /// Live process-resource snapshot for one instance's stdio process tree.
    /// `None` for HTTP instances, unknown instances, or a process that has
    /// already exited (the PID comes from the live connection, so there is no
    /// stale entry to clean up).
    pub(crate) async fn process_resources(
        &self,
        instance_id: InstanceId,
    ) -> Option<crate::health::process_monitor::ProcessResourceSample> {
        let pid = self.stdio_pid(instance_id).await?;
        let mut samples =
            crate::health::process_monitor::ProcessResourceMonitor::sample_trees_detached(
                Arc::clone(&self.process_monitor),
                vec![pid],
            )
            .await;
        samples.remove(&pid)
    }

    /// One sweep for many instances (service list rows). Instances without a
    /// live stdio process are absent from the result.
    pub(crate) async fn process_resources_many(
        &self,
        instance_ids: &[InstanceId],
    ) -> HashMap<InstanceId, crate::health::process_monitor::ProcessResourceSample> {
        let mut owner_of_pid: HashMap<u32, InstanceId> = HashMap::new();
        for instance_id in instance_ids {
            if let Some(pid) = self.stdio_pid(*instance_id).await {
                owner_of_pid.insert(pid, *instance_id);
            }
        }
        let roots: Vec<u32> = owner_of_pid.keys().copied().collect();
        // The sweep is a synchronous full-process refresh (sysinfo over /proc
        // or sysctl); run it on the blocking pool so the executor and every
        // timer on it keep ticking while it walks.
        crate::health::process_monitor::ProcessResourceMonitor::sample_trees_detached(
            Arc::clone(&self.process_monitor),
            roots,
        )
        .await
        .into_iter()
        .filter_map(|(pid, sample)| {
            owner_of_pid
                .remove(&pid)
                .map(|instance_id| (instance_id, sample))
        })
        .collect()
    }

    async fn stdio_pid(&self, instance_id: InstanceId) -> Option<u32> {
        let conn = self.connection_opt(instance_id).await?;
        // The per-instance lock is held for the whole handshake; a connecting
        // instance has no readable pid yet. Waiting here would stall every
        // service-list row on one connecting instance.
        let conn = conn.try_lock().ok()?;
        conn.stdio_pid()
    }

    pub(crate) async fn observe_tool_task(
        &self,
        instance_id: InstanceId,
        task: McpTask,
        tool_name: Option<&str>,
    ) -> Result<McpTaskRecord> {
        self.observe_task(instance_id, task, tool_name).await
    }

    async fn observe_task(
        &self,
        instance_id: InstanceId,
        task: McpTask,
        tool_name: Option<&str>,
    ) -> Result<McpTaskRecord> {
        self.task_state
            .observe(instance_id, task, tool_name)
            .await
            .map_err(|error| Error::new(FailureCode::TaskStateFailed, error.to_string()))
    }

    async fn record_task_error(&self, instance_id: InstanceId, task_id: &str, error: &Error) {
        if let Err(state_error) = self
            .task_state
            .record_error(instance_id, task_id, error.to_string())
            .await
        {
            tracing::warn!("[TASKS] failed to persist task result error: {state_error}");
        }
    }

    async fn mark_tasks_disconnected(&self, instance_id: InstanceId, reason: &str) -> Result<()> {
        self.task_state
            .mark_disconnected(instance_id, reason)
            .await
            .map_err(|error| Error::new(FailureCode::TaskStateFailed, error.to_string()))
    }

    async fn recover_tasks(&self, instance_id: InstanceId) {
        let records = match self.task_state.list(instance_id).await {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!("[TASKS] failed to load task records for recovery: {error}");
                return;
            }
        };
        for record in records {
            if record.task.status.is_terminal() {
                continue;
            }
            if let Err(error) = self.get_task(instance_id, &record.task_id).await {
                self.record_task_error(instance_id, &record.task_id, &error)
                    .await;
            }
        }
    }
}
