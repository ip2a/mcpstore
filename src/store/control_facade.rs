use crate::auth::{AuthStatus, AuthStatusView, AuthorizationStart};
use crate::config::ScopeDescriptor;
use crate::state::ServiceStateManagerError;
use crate::store::prelude::*;
use serde_json::Value;

/// The durable vehicle of a terminal verdict whose state write could not
/// land yet: parked the instant the budget fires, queryable from that
/// moment, and backfilled by attribution at boot or before the instance's
/// next connect. Keyed per attempt — one verdict per attempt.
const CONNECT_VERDICT_ENTITY: &str = "connect_verdicts";

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PendingConnectVerdict {
    instance_id: InstanceId,
    connect_attempt: u64,
    failure: crate::state::FailureInfo,
}

fn connect_verdict_key(instance_id: InstanceId, attempt: u64) -> String {
    format!("{instance_id}:{attempt}")
}

/// What [`MCPStore::record_failure_owned`] did with a terminal verdict.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RecordOutcome {
    /// The verdict is in the state store, queryable now.
    Landed,
    /// The verdict lost its ownership (newer attempt, explicit stop, stale
    /// rejection at the state commit) — final, never replay.
    Superseded,
    /// State writes are unavailable; the caller may replay.
    Retry,
}

impl MCPStore {
    pub async fn add_service(&self, service_name: &str, config: ServerConfig) -> Result<()> {
        self.kernel
            .control
            .add_service(self, service_name, config)
            .await
    }

    /// Create a definition or attach missing scopes from `config._mcpstore.scopes`.
    /// Prefer this for product "add service" flows; use [`Self::add_service`] when
    /// a hard create-only failure is required.
    pub async fn add_service_into_scopes(
        &self,
        service_name: &str,
        config: ServerConfig,
    ) -> Result<()> {
        self.kernel
            .control
            .add_service_into_scopes(self, service_name, config)
            .await
    }

    pub async fn remove_service(&self, service_name: &str) -> Result<()> {
        self.kernel.control.remove_service(self, service_name).await
    }

    pub async fn update_service(&self, service_name: &str, config: ServerConfig) -> Result<()> {
        self.kernel
            .control
            .update_service(self, service_name, config)
            .await
    }

    pub async fn patch_service(&self, service_name: &str, updates: Value) -> Result<()> {
        self.kernel
            .control
            .patch_service(self, service_name, updates)
            .await
    }

    pub async fn declare_service_scope(
        &self,
        service_name: &str,
        scope: &ScopeRef,
        descriptor: ScopeDescriptor,
    ) -> Result<InstanceId> {
        self.kernel
            .control
            .declare_service_scope(self, service_name, scope, descriptor)
            .await
    }

    /// First-login write path: replace only the scope's `auth` config member
    /// and `auth_method` intent, preserving every other scope setting and the
    /// definition. `None` auth removes the grant.
    pub async fn patch_service_scope_auth(
        &self,
        service_name: &str,
        scope: &ScopeRef,
        auth: Option<Value>,
        auth_method: Option<crate::auth::AuthMethod>,
    ) -> Result<InstanceId> {
        self.kernel
            .control
            .patch_service_scope_auth(self, service_name, scope, auth, auth_method)
            .await
    }

    /// Read-only scope descriptor lookup (`None` when undeclared).
    pub async fn get_service_scope_descriptor(
        &self,
        service_name: &str,
        scope: &ScopeRef,
    ) -> Result<Option<ScopeDescriptor>> {
        self.kernel
            .control
            .get_service_scope_descriptor(self, service_name, scope)
            .await
    }

    pub async fn remove_service_scope(&self, service_name: &str, scope: &ScopeRef) -> Result<()> {
        self.kernel
            .control
            .remove_service_scope(self, service_name, scope)
            .await
    }

    /// Subscribe to registry membership changes (the instance-id read view:
    /// scope declarations, connect-driven registrations, config reloads,
    /// reconcile swaps). The epoch advances only when the membership set
    /// changes — not on in-place instance updates (tool refreshes, config
    /// revisions) — so consumers can cheaply re-read the read view.
    pub fn subscribe_scope_membership_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.kernel.control.registry.subscribe_membership()
    }

    pub async fn connect_service(&self, instance_id: InstanceId) -> Result<()> {
        self.kernel.control.connect_service(self, instance_id).await
    }

    pub async fn disconnect_service(&self, instance_id: InstanceId) -> Result<()> {
        self.kernel
            .control
            .disconnect_service(self, instance_id)
            .await
    }

    pub async fn restart_service(&self, instance_id: InstanceId) -> Result<()> {
        self.kernel.control.restart_service(self, instance_id).await
    }

    pub async fn reset_config(&self) -> Result<()> {
        self.kernel.control.reset_config(self).await
    }

    pub async fn reset_scope(&self, scope: &ScopeRef) -> Result<()> {
        self.kernel.control.reset_scope(self, scope).await
    }

    /// Standalone OAuth preflight probe, retained as an explicit check. The
    /// connect path no longer calls it — auth detection rides the real
    /// handshake — so this is currently exercised from tests only.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn ensure_http_oauth_config(&self, instance_id: InstanceId) -> Result<()> {
        self.kernel
            .control
            .ensure_http_oauth_config(self, instance_id)
            .await
    }

    pub(crate) async fn record_failure(
        &self,
        instance_id: InstanceId,
        error: &Error,
    ) -> Result<()> {
        // Entry point shared by tool-invocation paths and tests; connect-path
        // callers use `record_failure_in_phase` to name where they failed.
        self.record_failure_in_phase(instance_id, error, crate::state::FailurePhase::Recovery, 0)
            .await
    }

    pub(crate) async fn record_failure_in_phase(
        &self,
        instance_id: InstanceId,
        error: &Error,
        phase: crate::state::FailurePhase,
        connect_attempt: u64,
    ) -> Result<()> {
        self.kernel
            .control
            .record_failure(self, instance_id, error, phase, connect_attempt)
            .await
    }

    /// Park a terminal verdict durably before any slow write carries it.
    /// A replay task dies with its runtime; this record does not — the
    /// boot or the instance's next connect picks it up by attribution.
    pub(crate) async fn park_pending_connect_verdict(
        &self,
        instance_id: InstanceId,
        error: &Error,
        phase: crate::state::FailurePhase,
        connect_attempt: u64,
    ) -> Result<()> {
        let failure = crate::state::FailureInfo::from_error(phase, error);
        self.kernel
            .persistence
            .kv
            .put_entity(
                CONNECT_VERDICT_ENTITY,
                &connect_verdict_key(instance_id, connect_attempt),
                serde_json::json!({
                    "instance_id": instance_id,
                    "connect_attempt": connect_attempt,
                    "failure": failure,
                }),
            )
            .await
            .map_err(crate::error::Error::from)
    }

    pub(crate) async fn clear_pending_connect_verdict(
        &self,
        instance_id: InstanceId,
        connect_attempt: u64,
    ) -> Result<()> {
        self.kernel
            .persistence
            .kv
            .delete_entity(
                CONNECT_VERDICT_ENTITY,
                &connect_verdict_key(instance_id, connect_attempt),
            )
            .await
            .map_err(crate::error::Error::from)
    }

    /// Backfill every parked verdict whose state write never landed. The
    /// state machine's own ownership rules decide each landing — a verdict
    /// the state already follows, refuses as stale, or has no instance for
    /// is obsolete and its pending record is cleared; a verdict state
    /// writes cannot carry yet stays parked for the next boot. Racing
    /// backfills are safe: the machine's duplicate ruling makes the second
    /// application a no-op, and the clear is idempotent.
    pub(crate) async fn backfill_pending_connect_verdicts(&self) -> Result<()> {
        let pending = self
            .kernel
            .persistence
            .kv
            .get_all_entities(CONNECT_VERDICT_ENTITY)
            .await?;
        for (key, value) in pending {
            let parsed = match serde_json::from_value::<PendingConnectVerdict>(value) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(key, "dropping an unreadable pending connect verdict: {error}");
                    let _ = self.kernel.persistence.kv.delete_entity(
                        CONNECT_VERDICT_ENTITY,
                        &key,
                    );
                    continue;
                }
            };
            let error = Error::new(
                parsed.failure.code,
                parsed.failure.message.clone(),
            );
            let outcome = self
                .record_failure_in_phase(
                    parsed.instance_id,
                    &error,
                    parsed.failure.phase,
                    parsed.connect_attempt,
                )
                .await;
            match outcome {
                Ok(()) => {
                    let _ = self
                        .clear_pending_connect_verdict(
                            parsed.instance_id,
                            parsed.connect_attempt,
                        )
                        .await;
                }
                Err(record_error) => {
                    let obsolete = record_error.code() == crate::error::FailureCode::ServiceNotFound
                        || std::error::Error::source(&record_error)
                            .and_then(|cause| cause.downcast_ref::<ServiceStateManagerError>())
                            .is_some_and(|inner| {
                                matches!(
                                    inner,
                                    ServiceStateManagerError::InvalidTransition(_)
                                        | ServiceStateManagerError::NotFound(_)
                                )
                            });
                    if obsolete {
                        let _ = self
                            .clear_pending_connect_verdict(
                                parsed.instance_id,
                                parsed.connect_attempt,
                            )
                            .await;
                    } else {
                        tracing::warn!(
                            %key,
                            "pending connect verdict stays parked for the next backfill: {record_error}"
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// The hard-timeout boundary's failure record, with the ownership
    /// adjudication folded in so every replay re-checks it:
    /// - `Superseded` — a newer attempt owns the pool entry, or the instance
    ///   was explicitly stopped, or the state machine refused the verdict as
    ///   stale. Final; a replay can never win these.
    /// - `Retry` — state writes are unavailable; the caller may replay.
    pub(crate) async fn record_failure_owned(
        &self,
        instance_id: InstanceId,
        error: Error,
        phase: crate::state::FailurePhase,
        connect_attempt: u64,
    ) -> RecordOutcome {
        if connect_attempt != 0
            && self.kernel.execution.pool.connect_attempt(instance_id) != connect_attempt
        {
            return RecordOutcome::Superseded;
        }
        if let Ok(Some(state)) = self.kernel.control.state.get(instance_id).await {
            if state.desired == crate::state::DesiredState::Stopped {
                return RecordOutcome::Superseded;
            }
        }
        match self
            .record_failure_in_phase(instance_id, &error, phase, connect_attempt)
            .await
        {
            Ok(()) => RecordOutcome::Landed,
            Err(record_error) => {
                let stale = std::error::Error::source(&record_error)
                    .and_then(|cause| cause.downcast_ref::<ServiceStateManagerError>())
                    .is_some_and(|inner| {
                        matches!(inner, ServiceStateManagerError::InvalidTransition(_))
                    });
                if stale {
                    RecordOutcome::Superseded
                } else {
                    RecordOutcome::Retry
                }
            }
        }
    }
    pub async fn auth_status(&self, instance_id: InstanceId) -> AuthStatus {
        self.kernel.control.auth_status(self, instance_id).await
    }

    pub async fn auth_status_view(&self, instance_id: InstanceId) -> Result<AuthStatusView> {
        self.kernel
            .control
            .auth_status_view(self, instance_id)
            .await
    }

    pub async fn begin_authorization(&self, instance_id: InstanceId) -> Result<AuthorizationStart> {
        self.kernel
            .control
            .begin_authorization(self, instance_id)
            .await
    }

    pub async fn authorization_callback_uri(
        &self,
        instance_id: InstanceId,
    ) -> Result<Option<String>> {
        self.kernel
            .control
            .authorization_callback_uri(self, instance_id)
            .await
    }

    pub async fn complete_authorization(
        &self,
        instance_id: InstanceId,
        callback_url: &str,
    ) -> Result<()> {
        self.kernel
            .control
            .complete_authorization(self, instance_id, callback_url)
            .await
    }

    pub async fn complete_authorization_callback(
        &self,
        instance_id: InstanceId,
        code: &str,
        state: &str,
        issuer: Option<&str>,
    ) -> Result<()> {
        self.kernel
            .control
            .complete_authorization_callback(self, instance_id, code, state, issuer)
            .await
    }

    pub async fn refresh_authorization(&self, instance_id: InstanceId) -> Result<()> {
        self.kernel
            .control
            .refresh_authorization(self, instance_id)
            .await
    }

    pub async fn begin_scope_upgrade(
        &self,
        instance_id: InstanceId,
        required_scope: &str,
    ) -> Result<AuthorizationStart> {
        self.kernel
            .control
            .begin_scope_upgrade(self, instance_id, required_scope)
            .await
    }

    /// Recovers a pending browser authorization after timeout or denial.
    /// Generation-bound via `expected_state` (the CSRF state returned by
    /// [`MCPStore::begin_authorization`]): a stale abandon cannot cancel a
    /// newer authorization.
    pub async fn abandon_authorization(
        &self,
        instance_id: InstanceId,
        expected_state: Option<&str>,
    ) {
        self.kernel
            .control
            .auth
            .abandon_authorization(instance_id, expected_state)
            .await;
    }

    pub async fn save_oauth_client_secret(
        &self,
        instance_id: InstanceId,
        secret: String,
    ) -> Result<()> {
        self.kernel
            .control
            .save_oauth_client_secret(self, instance_id, secret)
            .await
    }

    /// Removes a previously saved OAuth client secret from the keyring.
    pub async fn clear_oauth_client_secret(&self, instance_id: InstanceId) -> Result<()> {
        self.kernel
            .control
            .clear_oauth_client_secret(self, instance_id)
            .await
    }

    pub async fn save_oauth_private_key(
        &self,
        instance_id: InstanceId,
        private_key: Vec<u8>,
    ) -> Result<()> {
        self.kernel
            .control
            .save_oauth_private_key(self, instance_id, private_key)
            .await
    }

    pub async fn clear_oauth_private_key(&self, instance_id: InstanceId) -> Result<()> {
        self.kernel
            .control
            .clear_oauth_private_key(self, instance_id)
            .await
    }

    pub async fn logout_authorization(&self, instance_id: InstanceId) -> Result<()> {
        self.kernel
            .control
            .logout_authorization(self, instance_id)
            .await
    }
}
