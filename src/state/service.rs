use serde::{Deserialize, Serialize};

use crate::identity::{InstanceId, ScopeRef};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    Running,
    Stopped,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimePhase {
    Stopped,
    Starting,
    Running,
    Stopping,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    Unknown,
    Healthy,
    Degraded,
    Unhealthy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RecoveryState {
    Idle,
    Waiting {
        attempt: u32,
        retry_at: f64,
        hard_deadline: f64,
    },
    Probing {
        attempt: u32,
        hard_deadline: f64,
    },
    Exhausted {
        attempts: u32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AuthState {
    NotRequired,
    Unauthenticated,
    Authorizing,
    Authenticated,
    Refreshing,
    ScopeUpgradeRequired { required_scope: Option<String> },
    Failed,
}

impl AuthState {
    fn satisfied(&self) -> bool {
        matches!(self, Self::NotRequired | Self::Authenticated)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolsStatus {
    Unknown,
    Syncing,
    Ready,
    Stale,
    Failed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolAvailability {
    Available,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolStateItem {
    pub name: String,
    pub availability: ToolAvailability,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolsState {
    pub status: ToolsStatus,
    pub items: Vec<ToolStateItem>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct HealthMetrics {
    pub error_rate: Option<f64>,
    pub latency_p95_ms: Option<f64>,
    pub latency_p99_ms: Option<f64>,
    pub sample_size: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessStatus {
    Unknown,
    Ready,
    NotReady,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessReason {
    Unknown,
    Stopped,
    Starting,
    Recovering,
    Unhealthy,
    AuthRequired,
    ToolsNotReady,
    Ready,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Readiness {
    pub status: ReadinessStatus,
    pub reason: ReadinessReason,
    pub message: Option<String>,
    pub last_transition_at: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailurePhase {
    Start,
    Transport,
    Health,
    Recovery,
    Auth,
    Tools,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailureInfo {
    pub phase: FailurePhase,
    pub code: crate::error::FailureCode,
    pub retryable: bool,
    pub message: String,
    pub since: i64,
}

impl FailureInfo {
    /// Build from a unified error; `retryable` derives from the code's recovery policy.
    pub fn from_error(phase: FailurePhase, error: &crate::error::Error) -> Self {
        Self {
            phase,
            code: error.code(),
            retryable: error.retryable(),
            message: error.message().to_string(),
            since: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServiceState {
    pub instance_id: InstanceId,
    pub service_name: String,
    pub scope: ScopeRef,
    /// Node owning this column (state columns): `control` is authoritative; the rest are each data node's own observation column.
    #[serde(default = "default_state_node")]
    pub node: String,
    pub desired: DesiredState,
    pub phase: RuntimePhase,
    pub health: HealthState,
    pub health_metrics: HealthMetrics,
    pub last_observed_at: Option<i64>,
    pub recovery: RecoveryState,
    pub auth: AuthState,
    pub tools: ToolsState,
    pub readiness: Readiness,
    pub failure: Option<FailureInfo>,
    /// The connect attempt this state's lifecycle currently follows (0 =
    /// unattributed). Stamped by attributed start/connect events, it is the
    /// ownership floor an attributed terminal verdict must meet: a late
    /// boundary from a superseded attempt is refused at state commit.
    #[serde(default)]
    pub connect_attempt: u64,
    pub version: u64,
    pub updated_at: i64,
}

pub fn default_state_node() -> String {
    "control".to_string()
}

/// The recovery verdict for a failed attempt, written in the SAME state
/// write as the failure itself: a reader can never observe a failure without
/// its scheduled retry (or exhaustion) — the old two-dispatch sequence
/// exposed a failure-only state between the writes and let a stalled event
/// subscriber delay the retry decision past the cleanup budget.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RecoveryDecision {
    Scheduled {
        attempt: u32,
        retry_at: f64,
        hard_deadline: f64,
    },
    Exhausted {
        attempts: u32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ServiceStateEvent {
    /// An unattributed caller wants the desired state flipped to Running.
    /// The legacy constructor and JSON shape: no ownership floor is
    /// stamped, so nothing about this event participates in attempt
    /// attribution or stale-verdict rejection.
    StartRequested,
    StopRequested,
    StopFailed(FailureInfo),
    /// The transport came up under an unattributed path. Legacy shape: no
    /// ownership floor is stamped.
    TransportConnected,
    TransportStopped,
    TransportFailed(FailureInfo),
    /// A failed attempt plus its recovery verdict, applied atomically —
    /// the legacy unattributed shape: always applies, no attempt
    /// attribution, no stale-verdict rejection.
    AttemptFailed {
        failure: FailureInfo,
        recovery: RecoveryDecision,
    },
    /// A connect attempt claimed the instance for a fresh start. The
    /// attempt number stamps [`ServiceState::connect_attempt`] — the
    /// ownership floor every later adjudication reads.
    AttributedStartRequested {
        attempt: u64,
    },
    /// The transport came up under `attempt`; stamps the ownership floor.
    AttributedTransportConnected {
        attempt: u64,
    },
    /// A failed connect/recovery attempt plus its recovery verdict, applied
    /// atomically: one state version carries failure and decision together.
    /// `connect_attempt` is the attribution: 0 = unattributed (tool
    /// invocation paths), anything else must be at least the state's
    /// current attempt to land.
    AttributedAttemptFailed {
        failure: FailureInfo,
        recovery: RecoveryDecision,
        connect_attempt: u64,
    },
    HealthObserved {
        health: HealthState,
        metrics: HealthMetrics,
        failure: Option<FailureInfo>,
    },
    RecoveryScheduled {
        attempt: u32,
        retry_at: f64,
        hard_deadline: f64,
    },
    RecoveryProbeStarted {
        attempt: u32,
    },
    RecoveryProbeSucceeded,
    RecoveryExhausted {
        attempts: u32,
        failure: FailureInfo,
    },
    AuthChanged(AuthState, Option<FailureInfo>),
    ToolSyncStarted,
    ToolSyncSucceeded {
        tools: Vec<String>,
    },
    ToolSyncFailed(FailureInfo),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServiceStateError {
    #[error("event {event} is invalid while desired={desired:?}, phase={phase:?}")]
    InvalidTransition {
        event: &'static str,
        desired: DesiredState,
        phase: RuntimePhase,
    },
}

impl ServiceState {
    pub fn new(
        instance_id: InstanceId,
        service_name: String,
        scope: ScopeRef,
        desired: DesiredState,
        auth: AuthState,
        now: i64,
    ) -> Self {
        let phase = RuntimePhase::Stopped;
        let reason = if desired == DesiredState::Stopped {
            ReadinessReason::Stopped
        } else {
            ReadinessReason::Starting
        };
        Self {
            instance_id,
            service_name,
            scope,
            node: default_state_node(),
            desired,
            phase,
            health: HealthState::Unknown,
            health_metrics: HealthMetrics::default(),
            last_observed_at: None,
            recovery: RecoveryState::Idle,
            auth,
            tools: ToolsState {
                status: ToolsStatus::Unknown,
                items: Vec::new(),
            },
            readiness: Readiness {
                status: ReadinessStatus::NotReady,
                reason,
                message: None,
                last_transition_at: now,
            },
            failure: None,
            connect_attempt: 0,
            version: 0,
            updated_at: now,
        }
    }

    /// Apply one event. A duplicate verdict for an already-settled attempt
    /// is a silent no-op, not an error: external callers cannot observe
    /// whether the state moved, and the duplicate flag stays internal to
    /// the crate (see [`Self::apply_tracked`]).
    pub fn apply(
        &mut self,
        event: ServiceStateEvent,
        now: i64,
    ) -> Result<(), ServiceStateError> {
        self.apply_tracked(event, now).map(|_| ())
    }

    /// The tracked form of [`Self::apply`]: `Ok(true)` = the state moved
    /// (the caller must persist the new version and publish); `Ok(false)` =
    /// a duplicate verdict for an already-settled attempt — nothing
    /// changed, so the caller must neither bump the version nor emit an
    /// event.
    pub(crate) fn apply_tracked(
        &mut self,
        event: ServiceStateEvent,
        now: i64,
    ) -> Result<bool, ServiceStateError> {
        match event {
            ServiceStateEvent::StartRequested => {
                // Legacy unattributed start: the desired state flips, but
                // no ownership floor is stamped.
                self.desired = DesiredState::Running;
                self.phase = RuntimePhase::Starting;
                self.health = HealthState::Unknown;
                self.health_metrics = HealthMetrics::default();
                self.last_observed_at = None;
                self.recovery = RecoveryState::Idle;
                self.failure = None;
            }
            ServiceStateEvent::AttributedStartRequested { attempt } => {
                self.connect_attempt = self.connect_attempt.max(attempt);
                self.desired = DesiredState::Running;
                self.phase = RuntimePhase::Starting;
                self.health = HealthState::Unknown;
                self.health_metrics = HealthMetrics::default();
                self.last_observed_at = None;
                self.recovery = RecoveryState::Idle;
                self.failure = None;
            }
            ServiceStateEvent::StopRequested => {
                self.desired = DesiredState::Stopped;
                self.phase = if self.phase == RuntimePhase::Stopped {
                    RuntimePhase::Stopped
                } else {
                    RuntimePhase::Stopping
                };
                self.recovery = RecoveryState::Idle;
                self.failure = None;
            }
            ServiceStateEvent::StopFailed(failure) => {
                if self.desired != DesiredState::Stopped || self.phase != RuntimePhase::Stopping {
                    return Err(self.invalid("stop_failed"));
                }
                self.phase = RuntimePhase::Running;
                self.failure = Some(failure);
            }
            ServiceStateEvent::TransportConnected => {
                // Legacy unattributed transport: the phase flips, but no
                // ownership floor is stamped.
                self.require_running("transport_connected")?;
                self.phase = RuntimePhase::Running;
                self.health = HealthState::Unknown;
                self.health_metrics = HealthMetrics::default();
                self.last_observed_at = None;
                if !matches!(self.recovery, RecoveryState::Probing { .. }) {
                    self.recovery = RecoveryState::Idle;
                }
                self.failure = None;
            }
            ServiceStateEvent::AttributedTransportConnected { attempt } => {
                self.require_running("transport_connected")?;
                self.connect_attempt = self.connect_attempt.max(attempt);
                self.phase = RuntimePhase::Running;
                self.health = HealthState::Unknown;
                self.health_metrics = HealthMetrics::default();
                self.last_observed_at = None;
                if !matches!(self.recovery, RecoveryState::Probing { .. }) {
                    self.recovery = RecoveryState::Idle;
                }
                self.failure = None;
            }
            ServiceStateEvent::TransportStopped => {
                self.phase = RuntimePhase::Stopped;
                self.health = if self.desired == DesiredState::Running {
                    HealthState::Unhealthy
                } else {
                    HealthState::Unknown
                };
                self.tools.status = ToolsStatus::Stale;
                if self.desired == DesiredState::Stopped {
                    self.recovery = RecoveryState::Idle;
                }
            }
            ServiceStateEvent::TransportFailed(failure) => {
                self.require_running("transport_failed")?;
                self.phase = RuntimePhase::Stopped;
                self.health = HealthState::Unhealthy;
                self.tools.status = ToolsStatus::Stale;
                self.failure = Some(failure);
            }
            ServiceStateEvent::AttemptFailed { failure, recovery } => {
                // Legacy unattributed verdict: always applies — no dedup,
                // no staleness gate, no floor bump.
                self.require_running("attempt_failed")?;
                self.phase = RuntimePhase::Stopped;
                self.health = HealthState::Unhealthy;
                self.tools.status = ToolsStatus::Stale;
                self.failure = Some(failure);
                match recovery {
                    RecoveryDecision::Scheduled {
                        attempt,
                        retry_at,
                        hard_deadline,
                    } => self.recovery = RecoveryState::Waiting {
                        attempt,
                        retry_at,
                        hard_deadline,
                    },
                    RecoveryDecision::Exhausted { attempts } => {
                        self.recovery = RecoveryState::Exhausted { attempts };
                    }
                }
            }
            ServiceStateEvent::AttributedAttemptFailed {
                failure,
                recovery,
                connect_attempt,
            } => {
                // One terminal verdict per connect attempt, decided AT the
                // state commit: a replay (or the abandon/boundary overlap of
                // one cancelled span) re-delivers a verdict this state
                // already settled — re-applying would double-count the
                // retry ladder, bump the version, and emit a second event
                // for the same verdict. The check spans every recovery state
                // the verdict's attempt may have moved through (Waiting and
                // Exhausted, plus Probing below), so the dedup survives
                // recovery state changes. The check lives here, inside the
                // dispatch lock, so two racing recorders for one attempt
                // cannot both pass a read-snapshot gate. Unattributed
                // verdicts (0) keep the legacy always-apply behavior.
                if connect_attempt != 0
                    && connect_attempt == self.connect_attempt
                    && matches!(
                        self.recovery,
                        RecoveryState::Waiting { .. } | RecoveryState::Exhausted { .. }
                    )
                {
                    return Ok(false);
                }
                // The Probing case needs a finer cut. Once the probing span's
                // own handshake landed, `AttributedTransportConnected` stamped
                // this attempt as the ownership floor, so the span's FIRST
                // verdict also matches `connect_attempt == self.connect_attempt`
                // here — blanket-dedup would swallow it and strand the state
                // in Probing forever (the worker skips Probing, so no retry
                // would ever fire). A first delivery and the settled
                // schedule's replay share every field but one: the decision.
                // The replay repeats the schedule that created this Probing
                // (`attempt` unchanged); the probing span's own verdict names
                // the NEXT ladder rung (`attempt + 1`, from the same ladder
                // retry.rs uses) or exhaustion. Only the repeat is a
                // duplicate; the first delivery must land.
                if connect_attempt != 0
                    && connect_attempt == self.connect_attempt
                    && matches!(self.recovery, RecoveryState::Probing { .. })
                {
                    let replay_of_current_schedule = match (&self.recovery, &recovery) {
                        (
                            RecoveryState::Probing { attempt, .. },
                            RecoveryDecision::Scheduled { attempt: scheduled, .. },
                        ) => scheduled == attempt,
                        _ => false,
                    };
                    // The decision alone cannot catch every replay: a
                    // backfill re-recording a verdict that was parked BEFORE
                    // this Probing began derives its decision at dispatch
                    // time, so it also names the next rung. Its tell is the
                    // failure identity: it re-delivers the very failure this
                    // state settled on entering Waiting (Probing keeps it),
                    // while the probing span's own failure is a new
                    // adjudication over a cleared failure. Only the identity
                    // repeat is a duplicate; the new failure must land.
                    let settled_failure_replayed = self.failure.as_ref().is_some_and(
                        |settled| {
                            settled.phase == failure.phase
                                && settled.code == failure.code
                                && settled.message == failure.message
                        },
                    );
                    if replay_of_current_schedule || settled_failure_replayed {
                        return Ok(false);
                    }
                }
                self.require_running("attempt_failed")?;
                // Ownership at the state commit: an attributed verdict older
                // than the attempt this state already follows must not
                // overwrite newer state — a late boundary from a superseded
                // attempt (or its replay) arrives here only to be refused.
                // Unattributed verdicts (0) keep the legacy behavior.
                if connect_attempt != 0 && connect_attempt < self.connect_attempt {
                    return Err(self.invalid("attempt_failed"));
                }
                self.connect_attempt = self.connect_attempt.max(connect_attempt);
                self.phase = RuntimePhase::Stopped;
                self.health = HealthState::Unhealthy;
                self.tools.status = ToolsStatus::Stale;
                self.failure = Some(failure);
                match recovery {
                    RecoveryDecision::Scheduled {
                        attempt,
                        retry_at,
                        hard_deadline,
                    } => self.recovery = RecoveryState::Waiting {
                        attempt,
                        retry_at,
                        hard_deadline,
                    },
                    RecoveryDecision::Exhausted { attempts } => {
                        self.recovery = RecoveryState::Exhausted { attempts };
                    }
                }
            }
            ServiceStateEvent::HealthObserved {
                health,
                metrics,
                failure,
            } => {
                if self.phase != RuntimePhase::Running {
                    return Err(self.invalid("health_observed"));
                }
                self.health = health;
                self.health_metrics = metrics;
                self.last_observed_at = Some(now);
                self.failure = failure;
            }
            ServiceStateEvent::RecoveryScheduled {
                attempt,
                retry_at,
                hard_deadline,
            } => {
                self.require_running("recovery_scheduled")?;
                if matches!(self.recovery, RecoveryState::Exhausted { .. }) {
                    return Err(self.invalid("recovery_scheduled"));
                }
                self.recovery = RecoveryState::Waiting {
                    attempt,
                    retry_at,
                    hard_deadline,
                };
            }
            ServiceStateEvent::RecoveryProbeStarted { attempt } => {
                self.require_running("recovery_probe_started")?;
                if !matches!(self.recovery, RecoveryState::Waiting { .. }) {
                    return Err(self.invalid("recovery_probe_started"));
                }
                let hard_deadline = match self.recovery {
                    RecoveryState::Waiting { hard_deadline, .. } => hard_deadline,
                    _ => return Err(self.invalid("recovery_probe_started")),
                };
                self.phase = RuntimePhase::Starting;
                self.recovery = RecoveryState::Probing {
                    attempt,
                    hard_deadline,
                };
            }
            ServiceStateEvent::RecoveryProbeSucceeded => {
                self.require_running("recovery_probe_succeeded")?;
                if self.phase != RuntimePhase::Running
                    || !matches!(self.recovery, RecoveryState::Probing { .. })
                {
                    return Err(self.invalid("recovery_probe_succeeded"));
                }
                self.recovery = RecoveryState::Idle;
                self.failure = None;
            }
            ServiceStateEvent::RecoveryExhausted { attempts, failure } => {
                self.require_running("recovery_exhausted")?;
                self.phase = RuntimePhase::Stopped;
                self.health = HealthState::Unhealthy;
                self.recovery = RecoveryState::Exhausted { attempts };
                self.failure = Some(failure);
            }
            ServiceStateEvent::AuthChanged(auth, failure) => {
                self.auth = auth;
                // Auth status writes are frequent (every auth view read re-initializes
                // status); a None failure here means "no auth failure", not "clear the
                // connect failure". Only an explicit auth failure may overwrite it.
                self.failure = failure.or(self.failure.take());
            }
            ServiceStateEvent::ToolSyncStarted => self.tools.status = ToolsStatus::Syncing,
            ServiceStateEvent::ToolSyncSucceeded { tools } => {
                self.tools.status = ToolsStatus::Ready;
                self.tools.items = tools
                    .into_iter()
                    .map(|name| ToolStateItem {
                        name,
                        availability: ToolAvailability::Available,
                    })
                    .collect();
            }
            ServiceStateEvent::ToolSyncFailed(failure) => {
                self.tools.status = ToolsStatus::Failed;
                self.failure = Some(failure);
            }
        }
        self.version = self.version.saturating_add(1);
        self.updated_at = now;
        self.refresh_readiness(now);
        Ok(true)
    }

    fn require_running(&self, event: &'static str) -> Result<(), ServiceStateError> {
        if self.desired == DesiredState::Running {
            Ok(())
        } else {
            Err(self.invalid(event))
        }
    }

    fn invalid(&self, event: &'static str) -> ServiceStateError {
        ServiceStateError::InvalidTransition {
            event,
            desired: self.desired,
            phase: self.phase,
        }
    }

    fn refresh_readiness(&mut self, now: i64) {
        // The reason must say WHY the service is not ready, never echo a
        // generic phase. The recovery decision comes first: a scheduled
        // retry reports Recovering even though the phase fell back to
        // Stopped/Starting, and exhaustion reports Unhealthy — both used to
        // read as a perpetual "Starting", hiding the failure.
        let (status, reason) = if self.desired == DesiredState::Stopped {
            (ReadinessStatus::NotReady, ReadinessReason::Stopped)
        } else if matches!(self.recovery, RecoveryState::Exhausted { .. }) {
            (ReadinessStatus::NotReady, ReadinessReason::Unhealthy)
        } else if !matches!(self.recovery, RecoveryState::Idle) {
            (ReadinessStatus::NotReady, ReadinessReason::Recovering)
        } else if self.health == HealthState::Unhealthy {
            (ReadinessStatus::NotReady, ReadinessReason::Unhealthy)
        } else if self.phase != RuntimePhase::Running {
            (ReadinessStatus::NotReady, ReadinessReason::Starting)
        } else if !self.auth.satisfied() {
            (ReadinessStatus::NotReady, ReadinessReason::AuthRequired)
        } else if self.tools.status != ToolsStatus::Ready {
            (ReadinessStatus::NotReady, ReadinessReason::ToolsNotReady)
        } else if matches!(self.health, HealthState::Healthy | HealthState::Degraded) {
            (ReadinessStatus::Ready, ReadinessReason::Ready)
        } else {
            (ReadinessStatus::Unknown, ReadinessReason::Unknown)
        };
        if self.readiness.status != status || self.readiness.reason != reason {
            self.readiness.last_transition_at = now;
        }
        self.readiness.status = status;
        self.readiness.reason = reason;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(desired: DesiredState) -> ServiceState {
        ServiceState::new(
            InstanceId::from_key(&crate::identity::ServiceInstanceKey::new(
                "test",
                ScopeRef::Store,
            )),
            "test".to_string(),
            ScopeRef::Store,
            desired,
            AuthState::NotRequired,
            1,
        )
    }

    fn failure(phase: FailurePhase, retryable: bool) -> FailureInfo {
        FailureInfo {
            phase,
            code: crate::error::FailureCode::Internal,
            retryable,
            message: "failure".to_string(),
            since: 2,
        }
    }

    #[test]
    fn from_error_carries_code_policy_and_message() {
        let error =
            crate::error::Error::new(crate::error::FailureCode::ConnectionRefused, "refused");
        let info = FailureInfo::from_error(FailurePhase::Recovery, &error);
        assert_eq!(info.code, crate::error::FailureCode::ConnectionRefused);
        assert!(info.retryable);
        assert_eq!(info.message, "refused");
    }

    #[test]
    fn persisted_failure_info_with_unknown_code_deserializes_as_internal() {
        let info: FailureInfo = serde_json::from_str(
            r#"{"phase":"recovery","code":"some_future_code","retryable":false,"message":"x","since":1}"#,
        )
        .unwrap();
        assert_eq!(info.code, crate::error::FailureCode::Internal);
    }

    /// Ownership at the state commit: an attributed terminal verdict older
    /// than the attempt the state already follows is refused outright — a
    /// late boundary from a superseded attempt cannot overwrite newer
    /// state. The current attempt's verdict lands; unattributed verdicts
    /// keep the legacy always-apply behavior.
    #[test]
    fn attempt_failed_refuses_verdicts_older_than_the_current_attempt() {
        let mut unattributed = state(DesiredState::Running);
        unattributed
            .apply(ServiceStateEvent::StartRequested, 2)
            .unwrap();
        unattributed
            .apply(
                ServiceStateEvent::AttributedAttemptFailed {
                    failure: failure(FailurePhase::Health, true),
                    recovery: RecoveryDecision::Exhausted { attempts: 1 },
                    connect_attempt: 0,
                },
                3,
            )
            .unwrap();
        assert_eq!(unattributed.phase, RuntimePhase::Stopped);

        let mut state = state(DesiredState::Running);
        state
            .apply(ServiceStateEvent::AttributedStartRequested { attempt: 2 }, 2)
            .unwrap();
        assert_eq!(state.connect_attempt, 2);

        let refused = state.apply(
            ServiceStateEvent::AttributedAttemptFailed {
                failure: failure(FailurePhase::Transport, true),
                recovery: RecoveryDecision::Exhausted { attempts: 1 },
                connect_attempt: 1,
            },
            3,
        );
        assert!(
            refused.is_err(),
            "a superseded attempt's verdict must not overwrite newer state"
        );
        assert_eq!(
            state.phase,
            RuntimePhase::Starting,
            "the refusal leaves the newer attempt's state untouched"
        );

        state
            .apply(
                ServiceStateEvent::AttributedAttemptFailed {
                    failure: failure(FailurePhase::Transport, true),
                    recovery: RecoveryDecision::Exhausted { attempts: 1 },
                    connect_attempt: 2,
                },
                4,
            )
            .unwrap();
        assert_eq!(state.phase, RuntimePhase::Stopped);
    }

    /// A settled attempt's verdict re-delivered is a no-op, not a
    /// re-application: the state machine reports "nothing moved" so the
    /// manager neither bumps the version nor publishes a second event —
    /// two racing recorders for one attempt land exactly one verdict.
    #[test]
    fn duplicate_attempt_verdict_is_a_no_op() {
        let mut state = state(DesiredState::Running);
        state
            .apply(ServiceStateEvent::AttributedStartRequested { attempt: 3 }, 2)
            .unwrap();
        state
            .apply(
                ServiceStateEvent::AttributedAttemptFailed {
                    failure: failure(FailurePhase::Tools, true),
                    recovery: RecoveryDecision::Scheduled {
                        attempt: 2,
                        retry_at: 10.0,
                        hard_deadline: 100.0,
                    },
                    connect_attempt: 3,
                },
                3,
            )
            .unwrap();
        let settled_version = state.version;
        let settled_recovery = state.recovery.clone();

        let reapplied = state
            .apply_tracked(
                ServiceStateEvent::AttributedAttemptFailed {
                    failure: failure(FailurePhase::Start, false),
                    recovery: RecoveryDecision::Exhausted { attempts: 9 },
                    connect_attempt: 3,
                },
                4,
            )
            .unwrap();
        assert!(
            !reapplied,
            "the duplicate verdict must report no movement, not a re-application"
        );
        assert_eq!(
            state.version, settled_version,
            "a duplicate verdict must not bump the state version"
        );
        assert_eq!(
            state.recovery, settled_recovery,
            "a duplicate verdict must not touch the settled recovery ladder"
        );
    }

    #[test]
    fn service_becomes_ready_only_after_transport_health_and_tools() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(ServiceStateEvent::TransportConnected, 3)
            .unwrap();
        state
            .apply(ServiceStateEvent::ToolSyncSucceeded { tools: vec![] }, 4)
            .unwrap();
        state
            .apply(
                ServiceStateEvent::HealthObserved {
                    health: HealthState::Healthy,
                    metrics: HealthMetrics::default(),
                    failure: None,
                },
                5,
            )
            .unwrap();
        assert_eq!(state.readiness.status, ReadinessStatus::Ready);
        assert_eq!(state.version, 4);
    }

    #[test]
    fn degraded_service_remains_ready() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(ServiceStateEvent::TransportConnected, 3)
            .unwrap();
        state
            .apply(ServiceStateEvent::ToolSyncSucceeded { tools: vec![] }, 4)
            .unwrap();
        state
            .apply(
                ServiceStateEvent::HealthObserved {
                    health: HealthState::Degraded,
                    metrics: HealthMetrics::default(),
                    failure: None,
                },
                5,
            )
            .unwrap();
        assert_eq!(state.readiness.status, ReadinessStatus::Ready);
    }

    #[test]
    fn stop_clears_recovery_and_readiness() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(
                ServiceStateEvent::RecoveryScheduled {
                    attempt: 1,
                    retry_at: 10.0,
                    hard_deadline: 30.0,
                },
                3,
            )
            .unwrap();
        state.apply(ServiceStateEvent::StopRequested, 4).unwrap();
        assert_eq!(state.desired, DesiredState::Stopped);
        assert_eq!(state.recovery, RecoveryState::Idle);
        assert_eq!(state.readiness.reason, ReadinessReason::Stopped);
    }

    #[test]
    fn failed_stop_preserves_desired_stop_and_running_transport() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(ServiceStateEvent::TransportConnected, 3)
            .unwrap();
        state.apply(ServiceStateEvent::StopRequested, 4).unwrap();
        state
            .apply(
                ServiceStateEvent::StopFailed(failure(FailurePhase::Transport, false)),
                5,
            )
            .unwrap();
        assert_eq!(state.desired, DesiredState::Stopped);
        assert_eq!(state.phase, RuntimePhase::Running);
        assert_eq!(state.readiness.status, ReadinessStatus::NotReady);
        assert!(state.failure.is_some());
    }

    #[test]
    fn unexpected_transport_loss_is_not_a_desired_stop() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(ServiceStateEvent::TransportConnected, 3)
            .unwrap();
        state
            .apply(
                ServiceStateEvent::TransportFailed(failure(FailurePhase::Transport, true)),
                4,
            )
            .unwrap();
        assert_eq!(state.desired, DesiredState::Running);
        assert_eq!(state.phase, RuntimePhase::Stopped);
        assert_eq!(state.health, HealthState::Unhealthy);
    }

    #[test]
    fn recovery_must_wait_before_probing() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        let error = state
            .apply(ServiceStateEvent::RecoveryProbeStarted { attempt: 1 }, 3)
            .unwrap_err();
        assert!(matches!(error, ServiceStateError::InvalidTransition { .. }));
    }

    #[test]
    fn recovery_probe_preserves_probing_until_explicit_success() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(
                ServiceStateEvent::RecoveryScheduled {
                    attempt: 1,
                    retry_at: 10.0,
                    hard_deadline: 30.0,
                },
                3,
            )
            .unwrap();
        state
            .apply(ServiceStateEvent::RecoveryProbeStarted { attempt: 1 }, 4)
            .unwrap();
        state
            .apply(ServiceStateEvent::TransportConnected, 5)
            .unwrap();
        assert!(matches!(state.recovery, RecoveryState::Probing { .. }));
        state
            .apply(ServiceStateEvent::RecoveryProbeSucceeded, 6)
            .unwrap();
        assert_eq!(state.recovery, RecoveryState::Idle);
    }

    #[test]
    fn failed_recovery_probe_cannot_be_marked_successful_before_running() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(
                ServiceStateEvent::RecoveryScheduled {
                    attempt: 1,
                    retry_at: 10.0,
                    hard_deadline: 30.0,
                },
                3,
            )
            .unwrap();
        state
            .apply(ServiceStateEvent::RecoveryProbeStarted { attempt: 1 }, 4)
            .unwrap();
        assert!(state
            .apply(ServiceStateEvent::RecoveryProbeSucceeded, 5)
            .is_err());
    }

    #[test]
    fn stopped_service_rejects_automatic_recovery() {
        let mut state = state(DesiredState::Stopped);
        let error = state
            .apply(
                ServiceStateEvent::RecoveryScheduled {
                    attempt: 1,
                    retry_at: 10.0,
                    hard_deadline: 30.0,
                },
                2,
            )
            .unwrap_err();
        assert!(matches!(error, ServiceStateError::InvalidTransition { .. }));
    }

    #[test]
    fn auth_and_tools_are_explicit_readiness_gates() {
        let mut state = ServiceState::new(
            InstanceId::from_key(&crate::identity::ServiceInstanceKey::new(
                "test",
                ScopeRef::Store,
            )),
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Running,
            AuthState::Unauthenticated,
            1,
        );
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(ServiceStateEvent::TransportConnected, 3)
            .unwrap();
        state
            .apply(ServiceStateEvent::ToolSyncSucceeded { tools: vec![] }, 4)
            .unwrap();
        state
            .apply(
                ServiceStateEvent::HealthObserved {
                    health: HealthState::Healthy,
                    metrics: HealthMetrics::default(),
                    failure: None,
                },
                5,
            )
            .unwrap();
        assert_eq!(state.readiness.reason, ReadinessReason::AuthRequired);
        state
            .apply(
                ServiceStateEvent::AuthChanged(AuthState::Authenticated, None),
                6,
            )
            .unwrap();
        assert_eq!(state.readiness.status, ReadinessStatus::Ready);
    }

    #[test]
    fn auth_status_write_preserves_connect_failure() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(
                ServiceStateEvent::TransportFailed(failure(FailurePhase::Transport, true)),
                3,
            )
            .unwrap();
        // Every auth view read re-initializes auth status with no failure
        // attached; that must not wipe the recorded connect failure.
        state
            .apply(
                ServiceStateEvent::AuthChanged(AuthState::NotRequired, None),
                4,
            )
            .unwrap();
        assert!(state.failure.is_some());
        // An explicit auth failure replaces it.
        state
            .apply(
                ServiceStateEvent::AuthChanged(
                    AuthState::Failed,
                    Some(failure(FailurePhase::Auth, true)),
                ),
                5,
            )
            .unwrap();
        assert_eq!(
            state.failure.as_ref().map(|info| info.phase),
            Some(FailurePhase::Auth)
        );
    }

    #[test]
    fn exhausted_recovery_requires_manual_start_to_clear() {
        let mut state = state(DesiredState::Running);
        state.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        state
            .apply(
                ServiceStateEvent::RecoveryExhausted {
                    attempts: 3,
                    failure: failure(FailurePhase::Recovery, false),
                },
                3,
            )
            .unwrap();
        assert!(matches!(
            state.recovery,
            RecoveryState::Exhausted { attempts: 3 }
        ));
        assert!(state
            .apply(
                ServiceStateEvent::RecoveryScheduled {
                    attempt: 4,
                    retry_at: 10.0,
                    hard_deadline: 20.0,
                },
                4,
            )
            .is_err());
        state.apply(ServiceStateEvent::StartRequested, 5).unwrap();
        assert_eq!(state.recovery, RecoveryState::Idle);
        assert_eq!(state.phase, RuntimePhase::Starting);
    }

    /// The pre-attribution JSON wire shapes must keep reading as the
    /// legacy unattributed variants — persisted journals written before
    /// the Attributed* split stay loadable, and they must land with
    /// legacy semantics (no ownership floor, always-apply verdicts).
    #[test]
    fn legacy_event_json_shapes_still_deserialize_as_unattributed() {
        let start: ServiceStateEvent =
            serde_json::from_value(serde_json::json!({"type": "start_requested"})).unwrap();
        assert_eq!(start, ServiceStateEvent::StartRequested);
        let connected: ServiceStateEvent =
            serde_json::from_value(serde_json::json!({"type": "transport_connected"})).unwrap();
        assert_eq!(connected, ServiceStateEvent::TransportConnected);

        let failure_json = serde_json::to_value(failure(FailurePhase::Transport, true)).unwrap();
        let verdict: ServiceStateEvent = serde_json::from_value(serde_json::json!({
            "type": "attempt_failed",
            "data": {
                "failure": failure_json,
                "recovery": {"status": "exhausted", "attempts": 3},
            },
        }))
        .unwrap();
        assert!(matches!(verdict, ServiceStateEvent::AttemptFailed { .. }));

        // Legacy constructor semantics: no floor is stamped, and the
        // verdict always applies — re-delivering the same verdict is not
        // deduplicated away the way attributed verdicts are.
        let mut legacy = state(DesiredState::Running);
        legacy.apply(ServiceStateEvent::StartRequested, 2).unwrap();
        assert_eq!(legacy.connect_attempt, 0);
        legacy.apply(ServiceStateEvent::TransportConnected, 3).unwrap();
        assert_eq!(legacy.connect_attempt, 0);
        assert_eq!(legacy.phase, RuntimePhase::Running);

        let verdict = || {
            ServiceStateEvent::AttemptFailed {
                failure: failure(FailurePhase::Transport, true),
                recovery: RecoveryDecision::Exhausted { attempts: 1 },
            }
        };
        legacy.apply(verdict(), 4).unwrap();
        assert_eq!(legacy.phase, RuntimePhase::Stopped);
        assert_eq!(legacy.connect_attempt, 0);
        assert!(legacy.apply_tracked(verdict(), 5).unwrap(), "legacy verdicts always re-apply");

        // The same payload WITH attribution dedups against itself, pinning
        // that the split variants — not the payload — carry the semantics.
        let mut attributed = state(DesiredState::Running);
        attributed
            .apply(ServiceStateEvent::AttributedStartRequested { attempt: 2 }, 2)
            .unwrap();
        let attributed_verdict = || {
            ServiceStateEvent::AttributedAttemptFailed {
                failure: failure(FailurePhase::Transport, true),
                recovery: RecoveryDecision::Exhausted { attempts: 1 },
                connect_attempt: 2,
            }
        };
        assert!(attributed.apply_tracked(attributed_verdict(), 3).unwrap());
        assert!(!attributed.apply_tracked(attributed_verdict(), 4).unwrap());
    }
}
