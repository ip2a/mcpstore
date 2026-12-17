use crate::state::{FailureInfo, FailurePhase, RecoveryState, ServiceState, ServiceStateEvent};
use crate::store::prelude::*;

impl MCPStore {
    pub(crate) async fn record_instance_failure(
        &self,
        instance_id: InstanceId,
        error: &Error,
        phase: FailurePhase,
    ) -> Result<ServiceState> {
        self.mark_instance_retryable_failure(instance_id, error, phase)
            .await
    }

    fn jitter_for_instance(&self, instance_id: InstanceId, attempts: u32) -> f64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        instance_id.hash(&mut hasher);
        attempts.hash(&mut hasher);
        let hash = hasher.finish();
        (hash as f64 / u64::MAX as f64) * 2.0 - 1.0
    }

    fn retry_delay_secs(&self, attempts: u32, instance_id: InstanceId) -> i64 {
        let exponent = attempts.saturating_sub(1).min(6);
        let delay = self
            .kernel
            .runtime
            .runtime_config
            .retry_backoff_base_secs
            .saturating_mul(2_i64.pow(exponent));
        let capped = delay.min(self.kernel.runtime.runtime_config.retry_backoff_max_secs);
        let jitter_ratio = self
            .kernel
            .runtime
            .runtime_config
            .backoff_jitter_ratio
            .clamp(0.0, 1.0);
        if jitter_ratio == 0.0 {
            return capped;
        }
        let jitter = self.jitter_for_instance(instance_id, attempts) * jitter_ratio;
        (capped as f64 * (1.0 + jitter)).max(0.0) as i64
    }

    pub(crate) fn retry_wait_seconds(state: &ServiceState, now: f64) -> Option<i64> {
        let RecoveryState::Waiting { retry_at, .. } = state.recovery else {
            return None;
        };
        (retry_at > now).then(|| (retry_at - now).ceil() as i64)
    }

    pub(crate) fn retry_exhausted(state: &ServiceState, now: f64) -> bool {
        match state.recovery {
            RecoveryState::Exhausted { .. } => true,
            RecoveryState::Waiting { hard_deadline, .. }
            | RecoveryState::Probing { hard_deadline, .. } => now >= hard_deadline,
            RecoveryState::Idle => false,
        }
    }

    pub(crate) fn retry_poll_interval(state: &ServiceState) -> std::time::Duration {
        let now = Self::now_timestamp_f64();
        if let RecoveryState::Waiting { retry_at, .. } = state.recovery {
            if retry_at > now {
                return std::time::Duration::from_secs_f64((retry_at - now).clamp(0.1, 1.0));
            }
        }
        std::time::Duration::from_millis(300)
    }

    pub(crate) async fn mark_instance_retryable_failure(
        &self,
        instance_id: InstanceId,
        error: &Error,
        phase: FailurePhase,
    ) -> Result<ServiceState> {
        let now = Self::now_timestamp();
        let now_f64 = now as f64;
        let current = match self.kernel.control.state.get(instance_id).await? {
            Some(current) => current,
            None => {
                // The registry still owns this instance (callers gate on
                // find_instance), but its state record vanished (kv
                // eviction / reload race). Recreate it instead of dropping
                // the failure on the floor — a missing record here used to
                // strand services in phase=Starting with recovery Idle.
                let instance = self
                    .kernel
                    .control
                    .registry
                    .find_instance(instance_id)
                    .await
                    .ok_or_else(|| {
                        Error::new(FailureCode::ServiceNotFound, instance_id.to_string())
                    })?;
                tracing::warn!(%instance_id, "state record missing; recreating before scheduling recovery");
                // DesiredState::Running is an inference, not a guess: every
                // caller of mark_instance_retryable_failure is a connect or
                // tool-call path, i.e. something just tried to USE the
                // instance. Recreating as Stopped would reject the recovery
                // events below (require_running) and strand the failure.
                // A user-stopped instance never reaches this path on its own:
                // the supervisor skips health observations unless phase is
                // Running, and a stopped instance has no state-driven
                // reconnect — reaching here implies an explicit action.
                let recreated = ServiceState::new(
                    instance_id,
                    instance.service_name.clone(),
                    instance.scope.clone(),
                    crate::state::DesiredState::Running,
                    crate::state::AuthState::NotRequired,
                    instance.added_time,
                );
                self.kernel.control.state.create(recreated).await?;
                self.kernel
                    .control
                    .state
                    .dispatch(instance_id, ServiceStateEvent::StartRequested, now)
                    .await?;
                self.kernel
                    .control
                    .state
                    .dispatch(instance_id, ServiceStateEvent::TransportConnected, now)
                    .await?;
                self.kernel
                    .control
                    .state
                    .get(instance_id)
                    .await?
                    .ok_or_else(|| {
                        Error::new(FailureCode::ServiceNotFound, instance_id.to_string())
                    })?
            }
        };
        let attempts = match current.recovery {
            RecoveryState::Waiting { attempt, .. }
            | RecoveryState::Probing { attempt, .. }
            | RecoveryState::Exhausted { attempts: attempt } => attempt.saturating_add(1),
            RecoveryState::Idle => 1,
        };
        let hard_deadline = match current.recovery {
            RecoveryState::Waiting { hard_deadline, .. }
            | RecoveryState::Probing { hard_deadline, .. } => hard_deadline,
            RecoveryState::Idle | RecoveryState::Exhausted { .. } => {
                now_f64
                    + self
                        .kernel
                        .runtime
                        .runtime_config
                        .reconnect_hard_timeout_secs as f64
            }
        };
        let lifecycle = self.resolved_instance_lifecycle(instance_id).await?;
        let should_restart = lifecycle
            .restart_policy
            .should_restart_after_failure(attempts as i32)
            && now_f64 < hard_deadline;
        // The phase says WHERE the attempt failed (start of a manual connect,
        // a recovery probe, the startup probe, tool sync), not just "the
        // recovery machinery ran" — read views surface it verbatim.
        let mut failure = FailureInfo::from_error(phase, error);
        failure.retryable = should_restart;
        failure.since = now;

        let failed = self
            .kernel
            .control
            .state
            .dispatch(
                instance_id,
                ServiceStateEvent::TransportFailed(failure.clone()),
                now,
            )
            .await?;
        if should_restart {
            let retry_at = now_f64 + self.retry_delay_secs(attempts, instance_id) as f64;
            Ok(self
                .kernel
                .control
                .state
                .dispatch(
                    instance_id,
                    ServiceStateEvent::RecoveryScheduled {
                        attempt: attempts,
                        retry_at,
                        hard_deadline,
                    },
                    now,
                )
                .await?)
        } else {
            let _ = failed;
            Ok(self
                .kernel
                .control
                .state
                .dispatch(
                    instance_id,
                    ServiceStateEvent::RecoveryExhausted { attempts, failure },
                    now,
                )
                .await?)
        }
    }
}
