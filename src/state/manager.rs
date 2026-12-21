use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::events::types::EventKind;
use crate::events::{Event, EventBus};
use crate::identity::InstanceId;
use crate::kv::{KvError, KvLayerManager};

use super::{ServiceState, ServiceStateError, ServiceStateEvent};

const SERVICE_STATE_TYPE: &str = "service_state";

#[derive(Debug, thiserror::Error)]
pub enum ServiceStateManagerError {
    #[error("service state not found: {0}")]
    NotFound(InstanceId),
    #[error(transparent)]
    InvalidTransition(#[from] ServiceStateError),
    #[error(transparent)]
    Kv(#[from] KvError),
    #[error("state operation exceeded its deadline")]
    Deadline,
    #[error(transparent)]
    Serialization(#[from] serde_json::Error),
}

/// Bound on ONE state-column operation while the per-instance lock is
/// held: a wedged backend must release the lock so a successor's state
/// traffic is never queued behind a stale write, and a replay caller
/// classifies this error as retryable and comes back later.
const STATE_OP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);

/// Fixed identifier of the control node in the state columns: `instance@control` is the authoritative column.
pub const CONTROL_NODE_ID: &str = "control";

pub struct ServiceStateManager {
    kv: Arc<KvLayerManager>,
    event_bus: EventBus,
    panel_id: String,
    locks: Mutex<HashMap<InstanceId, Arc<Mutex<()>>>>,
}

impl ServiceStateManager {
    /// The store discriminator the test-only fault hooks key on; see
    /// [`crate::kv::test_hooks`].
    #[cfg(test)]
    pub(crate) fn injection_scope(&self) -> u64 {
        self.kv.injection_scope()
    }

    pub fn new(kv: Arc<KvLayerManager>, event_bus: EventBus, panel_id: String) -> Self {
        Self {
            kv,
            event_bus,
            panel_id,
            locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn panel_id(&self) -> &str {
        &self.panel_id
    }

    fn own_key(&self, instance_id: InstanceId) -> String {
        format!("{instance_id}@{}", self.panel_id)
    }

    fn control_key(instance_id: InstanceId) -> String {
        format!("{instance_id}@{CONTROL_NODE_ID}")
    }

    /// Run one state-column operation under the per-op deadline.
    async fn bounded<T>(
        &self,
        op: impl std::future::Future<Output = std::result::Result<T, KvError>>,
    ) -> std::result::Result<T, ServiceStateManagerError> {
        match tokio::time::timeout(STATE_OP_DEADLINE, op).await {
            Ok(result) => result.map_err(Into::into),
            Err(_) => Err(ServiceStateManagerError::Deadline),
        }
    }

    pub async fn create(
        &self,
        state: ServiceState,
    ) -> Result<ServiceState, ServiceStateManagerError> {
        let lock = self.instance_lock(state.instance_id).await;
        let _guard = lock.lock().await;
        let mut state = state;
        state.node = self.panel_id.clone();
        self.bounded(
            self.kv
                .compare_and_put_state(
                    SERVICE_STATE_TYPE,
                    &self.own_key(state.instance_id),
                    None,
                    serde_json::to_value(&state)?,
                ),
        )
        .await?;
        Ok(state)
    }

    /// This node's own column: local truth of the connection (auth/recovery/facade context).
    pub async fn get(
        &self,
        instance_id: InstanceId,
    ) -> Result<Option<ServiceState>, ServiceStateManagerError> {
        let raw = self
            .bounded(self.kv.get_state(SERVICE_STATE_TYPE, &self.own_key(instance_id)))
            .await?;
        raw.map(serde_json::from_value)
            .transpose()
            .map_err(Into::into)
    }

    /// Display view: prefer the control authoritative column; fall back to this node's column.
    pub async fn get_display(
        &self,
        instance_id: InstanceId,
    ) -> Result<Option<ServiceState>, ServiceStateManagerError> {
        if let Some(state) = self
            .bounded(self.kv.get_state(SERVICE_STATE_TYPE, &Self::control_key(instance_id)))
            .await?
            .map(serde_json::from_value::<ServiceState>)
            .transpose()?
        {
            return Ok(Some(state));
        }
        self.get(instance_id).await
    }

    pub async fn dispatch(
        &self,
        instance_id: InstanceId,
        event: ServiceStateEvent,
        now: i64,
    ) -> Result<ServiceState, ServiceStateManagerError> {
        let lock = self.instance_lock(instance_id).await;
        let _guard = lock.lock().await;
        let (previous, seeded_from_control) = match self
            .bounded(self.kv.get_state(SERVICE_STATE_TYPE, &self.own_key(instance_id)))
            .await?
            .map(serde_json::from_value::<ServiceState>)
            .transpose()?
        {
            Some(previous) => (previous, false),
            // When this node's column is absent, create it using the control column as the base:
            // local observations get their own home and no longer cross-write the authoritative column.
            None => match self
                .bounded(
                    self.kv
                        .get_state(SERVICE_STATE_TYPE, &Self::control_key(instance_id)),
                )
                .await?
                .map(serde_json::from_value::<ServiceState>)
                .transpose()?
            {
                Some(mut seeded) => {
                    seeded.node = self.panel_id.clone();
                    seeded.version = 0;
                    (seeded, true)
                }
                None => return Err(ServiceStateManagerError::NotFound(instance_id)),
            },
        };
        let mut current = previous.clone();
        // A duplicate verdict (settled attempt re-delivered) moves nothing:
        // skip the CAS write and the fan-out entirely, the stored state is
        // already the verdict's landing.
        if !current.apply_tracked(event.clone(), now)? {
            return Ok(current);
        }
        // Column creation uses create-if-absent; updates keep CAS.
        let expected = (!seeded_from_control).then_some(previous.version);
        self.bounded(
            self.kv
                .compare_and_put_state(
                    SERVICE_STATE_TYPE,
                    &self.own_key(instance_id),
                    expected,
                    serde_json::to_value(&current)?,
                ),
        )
        .await?;
        // Detached fan-out, never on the state critical path: the KV write
        // above is the commit, so subscribers still observe a committed state
        // (each event carries its own previous/current payload), but a slow
        // or stalled subscriber can no longer serialize every state
        // transition of the instance — the old in-lock wait drove a
        // stalled recovery decision and a starved PID cleanup. Handlers run
        // to completion detached; the publish is never aborted mid-write.
        self.event_bus
            .publish(
                Event::new(
                    EventKind::ServiceStateChanged.as_str(),
                    serde_json::json!({
                        "instance_id": instance_id,
                        "event": event,
                        "previous": previous,
                        "current": current,
                    }),
                ),
                false,
            )
            .await;
        Ok(current)
    }

    /// Deletes only this node's own column; other nodes' observation columns are not ours.
    // ponytail: remove only clears the control column; data-node observation columns linger — add per-instance full-column cleanup when a real need appears
    pub async fn delete(&self, instance_id: InstanceId) -> Result<(), ServiceStateManagerError> {
        let lock = self.instance_lock(instance_id).await;
        let _guard = lock.lock().await;
        self.bounded(
            self.kv
                .delete_state(SERVICE_STATE_TYPE, &self.own_key(instance_id)),
        )
        .await?;
        self.locks.lock().await.remove(&instance_id);
        Ok(())
    }

    async fn instance_lock(&self, instance_id: InstanceId) -> Arc<Mutex<()>> {
        self.locks
            .lock()
            .await
            .entry(instance_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{ScopeRef, ServiceInstanceKey};
    use crate::kv::storage::memory_kv_store;
    use crate::state::{AuthState, DesiredState, RuntimePhase};

    fn manager() -> (Arc<ServiceStateManager>, EventBus) {
        manager_as(CONTROL_NODE_ID)
    }

    fn manager_as(panel_id: &str) -> (Arc<ServiceStateManager>, EventBus) {
        let event_bus = EventBus::with_history(10);
        let kv = Arc::new(KvLayerManager::new(memory_kv_store(), "state-test"));
        (
            Arc::new(ServiceStateManager::new(
                kv,
                event_bus.clone(),
                panel_id.to_string(),
            )),
            event_bus,
        )
    }

    fn initial() -> ServiceState {
        let scope = ScopeRef::Store;
        ServiceState::new(
            ServiceInstanceKey::new("test", scope.clone()).instance_id(),
            "test".to_string(),
            scope,
            DesiredState::Stopped,
            AuthState::NotRequired,
            1,
        )
    }

    #[tokio::test]
    async fn node_columns_do_not_clobber_each_other() {
        // A(control) and B(worker) share one storage: B's writes only land in its own column,
        // the control authoritative column is never cross-written (pitfall 3 fix); display reads prefer control.
        let kv = Arc::new(KvLayerManager::new(memory_kv_store(), "state-cols"));
        let bus = EventBus::with_history(10);
        let control = Arc::new(ServiceStateManager::new(
            kv.clone(),
            bus.clone(),
            CONTROL_NODE_ID.to_string(),
        ));
        let worker = Arc::new(ServiceStateManager::new(kv, bus, "worker".to_string()));

        let created = control.create(initial()).await.unwrap();
        let instance_id = created.instance_id;
        control
            .dispatch(instance_id, ServiceStateEvent::StartRequested, 2)
            .await
            .unwrap();
        control
            .dispatch(instance_id, ServiceStateEvent::TransportConnected, 3)
            .await
            .unwrap();

        // the worker observes its own side of the connection stopping: build its column from the control column, then record the event
        worker
            .dispatch(instance_id, ServiceStateEvent::TransportStopped, 4)
            .await
            .unwrap();

        let control_state = control.get(instance_id).await.unwrap().unwrap();
        assert_eq!(control_state.phase, RuntimePhase::Running);
        assert_eq!(control_state.node, CONTROL_NODE_ID);

        let worker_state = worker.get(instance_id).await.unwrap().unwrap();
        assert_eq!(worker_state.phase, RuntimePhase::Stopped);
        assert_eq!(worker_state.node, "worker");

        // Display view: the worker also sees control's authoritative Running instead of its own observation
        let display = worker.get_display(instance_id).await.unwrap().unwrap();
        assert_eq!(display.phase, RuntimePhase::Running);
    }

    #[tokio::test]
    async fn dispatch_commits_before_publishing_state_changed() {
        let (manager, event_bus) = manager();
        let state = manager.create(initial()).await.unwrap();
        let current = manager
            .dispatch(state.instance_id, ServiceStateEvent::StartRequested, 2)
            .await
            .unwrap();
        assert_eq!(current.phase, RuntimePhase::Starting);
        assert_eq!(manager.get(state.instance_id).await.unwrap(), Some(current));
        let history = event_bus.get_history(1).await;
        assert_eq!(
            history[0].event_type,
            EventKind::ServiceStateChanged.as_str()
        );
        assert_eq!(history[0].payload["current"]["version"], 1);
    }

    #[tokio::test]
    async fn duplicate_attempt_verdict_skips_the_write_and_the_publish() {
        let (manager, event_bus) = manager();
        let state = manager.create(initial()).await.unwrap();
        let id = state.instance_id;
        manager
            .dispatch(id, ServiceStateEvent::AttributedStartRequested { attempt: 4 }, 2)
            .await
            .unwrap();
        let verdict = || {
            ServiceStateEvent::AttributedAttemptFailed {
                failure: crate::state::FailureInfo::from_error(
                    crate::state::FailurePhase::Transport,
                    &crate::error::Error::new(
                        crate::error::FailureCode::ConnectionTimedOut,
                        "budget timeout".to_string(),
                    ),
                ),
                recovery: crate::state::RecoveryDecision::Scheduled {
                    attempt: 1,
                    retry_at: 9.0,
                    hard_deadline: 90.0,
                },
                connect_attempt: 4,
            }
        };
        manager.dispatch(id, verdict(), 3).await.unwrap();
        let settled = manager.get(id).await.unwrap().unwrap();
        assert_eq!(settled.version, 2);
        let published = event_bus.get_history(10).await.len();

        // The racing second recorder: same attempt, different verdict shape.
        // The state commit itself must refuse to re-apply it — no CAS write,
        // no version bump, no second publish.
        let again = manager.dispatch(id, verdict(), 4).await.unwrap();
        assert_eq!(again.version, settled.version);
        assert_eq!(again.recovery, settled.recovery);
        assert_eq!(manager.get(id).await.unwrap(), Some(settled));
        assert_eq!(
            event_bus.get_history(10).await.len(),
            published,
            "a duplicate verdict must not publish a second state event"
        );
    }

    #[tokio::test]
    async fn invalid_transition_does_not_change_persisted_state() {
        let (manager, _) = manager();
        let state = manager.create(initial()).await.unwrap();
        let result = manager
            .dispatch(state.instance_id, ServiceStateEvent::TransportConnected, 2)
            .await;
        assert!(matches!(
            result,
            Err(ServiceStateManagerError::InvalidTransition(_))
        ));
        assert_eq!(manager.get(state.instance_id).await.unwrap(), Some(state));
    }

    #[tokio::test]
    async fn concurrent_dispatches_are_serialized_per_instance() {
        let (manager, _) = manager();
        let state = manager.create(initial()).await.unwrap();
        let first = tokio::spawn({
            let manager = manager.clone();
            async move {
                manager
                    .dispatch(state.instance_id, ServiceStateEvent::StartRequested, 2)
                    .await
            }
        });
        let second = tokio::spawn({
            let manager = manager.clone();
            async move {
                manager
                    .dispatch(state.instance_id, ServiceStateEvent::ToolSyncStarted, 3)
                    .await
            }
        });
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        let current = manager.get(state.instance_id).await.unwrap().unwrap();
        assert_eq!(current.version, 2);
    }

    #[tokio::test]
    async fn duplicate_create_is_rejected() {
        let (manager, _) = manager();
        let state = manager.create(initial()).await.unwrap();
        let result = manager.create(state).await;
        assert!(matches!(
            result,
            Err(ServiceStateManagerError::Kv(KvError::Conflict(_)))
        ));
    }

    /// A wedged backend must not hold the per-instance lock forever: the
    /// write gives up inside the per-op deadline, surfaces the deadline
    /// error (a replay classifies it retryable), and the lock is released
    /// for the successor's traffic.
    #[tokio::test]
    async fn wedged_state_write_returns_inside_the_per_op_deadline() {
        let (manager, _) = manager();
        let state = manager.create(initial()).await.unwrap();
        let _fault = crate::kv::test_hooks::arm(crate::kv::test_hooks::WriteFault {
            store_scope: manager.injection_scope(),
            kind: "state",
            write_type: "service_state",
            key_contains: String::new(),
            value_contains: String::new(),
            action: crate::kv::test_hooks::FaultAction::Delay(2000),
        });
        let started = std::time::Instant::now();
        let result = manager
            .dispatch(
                state.instance_id,
                ServiceStateEvent::AttributedStartRequested { attempt: 1 },
                2,
            )
            .await;
        assert!(
            matches!(result, Err(ServiceStateManagerError::Deadline)),
            "a wedged state write must surface as the deadline error: {result:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(1500),
            "the deadline must fire inside the per-op bound, took {:?}",
            started.elapsed()
        );
    }
}
