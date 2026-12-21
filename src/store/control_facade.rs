use crate::auth::{AuthStatus, AuthStatusView, AuthorizationStart};
use crate::config::ScopeDescriptor;
use crate::state::ServiceStateManagerError;
use crate::store::prelude::*;
use serde_json::Value;

/// The durable vehicle of a terminal verdict whose state write could not
/// land yet: parked the instant the budget fires, queryable from that
/// moment, and backfilled by attribution at boot or before the instance's
/// next connect. Keyed per attempt AND per node — the state columns are
/// per instance@panel, so a verdict belongs to exactly one node's column,
/// and another node's backfill must never consume (or clear) it.
const CONNECT_VERDICT_ENTITY: &str = "connect_verdicts";

/// How long any single verdict-parking operation (park read+write, clear)
/// may take before the caller proceeds without it: a parked verdict left
/// behind is harmless — the first-writer park and the adopted-cause record
/// make any later re-application a no-op — while an unbounded wait can
/// stall the boundary's return past its own budget.
const VERDICT_OP_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PendingConnectVerdict {
    instance_id: InstanceId,
    connect_attempt: u64,
    failure: crate::state::FailureInfo,
    /// The panel whose state column this verdict belongs to.
    node: String,
}

fn connect_verdict_key(instance_id: InstanceId, attempt: u64, node: &str) -> String {
    format!("{instance_id}:{attempt}@{node}")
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
        let node = self.kernel.control.state.panel_id().to_string();
        let key = connect_verdict_key(instance_id, connect_attempt, &node);
        let failure = crate::state::FailureInfo::from_error(phase, error);
        // First writer wins ATOMICALLY: the absent-expected CAS makes the
        // park insert-only — two concurrent adjudicators race at the store
        // and the first-decided cause stands; the loser's later-observed
        // cause is dropped, and the recording path adopts whatever is
        // parked anyway. A read-then-put here could let two parkers both
        // observe an empty berth and the later one overwrite the first
        // cause.
        match self
            .kernel
            .persistence
            .kv
            .compare_and_put_entity(
                CONNECT_VERDICT_ENTITY,
                &key,
                None,
                serde_json::json!({
                    "instance_id": instance_id,
                    "connect_attempt": connect_attempt,
                    "node": node,
                    "failure": failure,
                }),
            )
            .await
        {
            Ok(()) => {}
            Err(crate::kv::KvError::Conflict(_)) => {
                tracing::debug!(
                    %key,
                    "verdict already parked for this attempt; the first-decided cause stands"
                );
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// The highest attempt number any parked verdict for this instance
    /// carries. A fresh connect's claim floor takes this into account, so
    /// a verdict parked before a restart can never share its number with
    /// the new incarnation's attempt — the number reuse that would let
    /// the old verdict adjudicate a healthy connection it never saw.
    /// Bounded by the verdict op window: a store wedged at this read
    /// fails the connect loudly instead of silently reusing a parked
    /// number.
    pub(crate) async fn max_parked_verdict_attempt(&self, instance_id: InstanceId) -> Result<u64> {
        let parked = match tokio::time::timeout(
            VERDICT_OP_WINDOW,
            self.kernel
                .persistence
                .kv
                .get_all_entities(CONNECT_VERDICT_ENTITY),
        )
        .await
        {
            Ok(result) => result?,
            Err(_elapsed) => {
                return Err(crate::error::Error::new(
                    crate::error::FailureCode::Internal,
                    "parked verdict attempt scan exceeded its window; refusing to reuse a parked attempt number",
                ));
            }
        };
        let prefix = format!("{instance_id}:");
        Ok(parked
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .filter_map(|key| {
                key[prefix.len()..]
                    .split('@')
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .max()
            .unwrap_or(0))
    }

    pub(crate) async fn clear_pending_connect_verdict(
        &self,
        instance_id: InstanceId,
        connect_attempt: u64,
    ) -> Result<()> {
        let node = self.kernel.control.state.panel_id().to_string();
        let key = connect_verdict_key(instance_id, connect_attempt, &node);
        // A wedged delete must not hold the connect boundary past its own
        // budget: a verdict left parked is harmless — the first-writer park
        // and the adopted-cause record make any re-application a no-op, and
        // the next backfill retries this clear.
        match tokio::time::timeout(
            VERDICT_OP_WINDOW,
            self.kernel
                .persistence
                .kv
                .delete_entity(CONNECT_VERDICT_ENTITY, &key),
        )
        .await
        {
            Ok(result) => result.map_err(crate::error::Error::from),
            Err(_elapsed) => {
                tracing::warn!("pending connect verdict clear timed out; leaving {key} parked");
                Ok(())
            }
        }
    }

    /// Backfill every parked verdict whose state write never landed. The
    /// state machine's own ownership rules decide each landing — a verdict
    /// the state already follows, refuses as stale, or has no instance for
    /// is obsolete and its pending record is cleared; a verdict state
    /// writes cannot carry yet stays parked for the next boot. Racing
    /// backfills are safe: the machine's duplicate ruling makes the second
    /// application a no-op, and the clear is idempotent.
    pub(crate) async fn backfill_pending_connect_verdicts(&self) -> Result<()> {
        // The queue read is part of the backfill's own budget: a store
        // wedged at this read would hold every boot and connect that
        // triggers the backfill. Skipping the pass leaves every verdict
        // parked — harmless — and the next backfill retries.
        let pending = match tokio::time::timeout(
            VERDICT_OP_WINDOW,
            self.kernel
                .persistence
                .kv
                .get_all_entities(CONNECT_VERDICT_ENTITY),
        )
        .await
        {
            Ok(result) => result?,
            Err(_elapsed) => {
                tracing::warn!(
                    "pending connect verdict queue read exceeded its window; skipping this backfill pass"
                );
                return Ok(());
            }
        };
        let node = self.kernel.control.state.panel_id().to_string();
        let own_suffix = format!("@{node}");
        for (key, value) in pending {
            // Only this node's column: a verdict parked by another panel
            // belongs to that panel's state column — our backfill must
            // never consume, clear, or project it.
            if !key.ends_with(&own_suffix) {
                continue;
            }
            let parsed = match serde_json::from_value::<PendingConnectVerdict>(value) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(key, "dropping an unreadable pending connect verdict: {error}");
                    match tokio::time::timeout(
                        VERDICT_OP_WINDOW,
                        self.kernel
                            .persistence
                            .kv
                            .delete_entity(CONNECT_VERDICT_ENTITY, &key),
                    )
                    .await
                    {
                        Ok(result) => {
                            if let Err(delete_error) = result {
                                tracing::warn!(
                                    key,
                                    "unreadable pending connect verdict delete failed: {delete_error}"
                                );
                            }
                        }
                        Err(_elapsed) => {
                            tracing::warn!(
                                key,
                                "unreadable pending connect verdict delete timed out; the next backfill retries"
                            );
                        }
                    }
                    continue;
                }
            };
            let error = Error::new(
                parsed.failure.code,
                parsed.failure.message.clone(),
            );
            #[cfg(test)]
            if parsed.instance_id
                == crate::ServiceInstanceKey::new(
                    "dashioverlap",
                    crate::ScopeRef::Store,
                )
                .instance_id()
                && !DASHI_PAUSED.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                DASHI_VERDICT_READ.notify_one();
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    DASHI_VERDICT_RESUME.notified(),
                )
                .await;
            }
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
                    let refused_as_stale = std::error::Error::source(&record_error)
                        .and_then(|cause| cause.downcast_ref::<ServiceStateManagerError>())
                        .is_some_and(|inner| {
                            matches!(
                                inner,
                                ServiceStateManagerError::InvalidTransition(_)
                                    | ServiceStateManagerError::NotFound(_)
                            )
                        });
                    // A stale refusal on a WRITTEN column is final (the
                    // state moved past this verdict); on a pristine column
                    // it only means nothing started there yet — the verdict
                    // stays parked and a later backfill lands or retires it.
                    let column_written = matches!(
                        self.state_column_is_pristine(parsed.instance_id).await,
                        Some(false)
                    );
                    let obsolete = refused_as_stale
                        && (record_error.code() == crate::error::FailureCode::ServiceNotFound
                            || column_written);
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

    /// Three-state answer: `Some(true)` when the instance's own state
    /// column is still pristine — nothing was written past creation
    /// (version <= 1, or the record is absent); `Some(false)` when
    /// something was written; `None` when the query itself failed. A
    /// refusal that reads like staleness on a pristine column is the
    /// column not having started yet, not an adjudication against this
    /// verdict; an UNKNOWN column must not be treated as written — the
    /// caller keeps the verdict parked and a later backfill retries the
    /// query.
    pub(crate) async fn state_column_is_pristine(
        &self,
        instance_id: InstanceId,
    ) -> Option<bool> {
        match self.kernel.control.state.get(instance_id).await {
            Ok(Some(state)) => Some(state.version <= 1),
            Ok(None) => Some(true),
            Err(_) => None,
        }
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
        // A verdict already parked for this attempt IS the first-decided
        // cause: the second adjudicator (an aborted span's cancel, a
        // replay's re-delivery) adopts it instead of overwriting with its
        // own later-observed cause.
        let mut error = error;
        let mut phase = phase;
        if connect_attempt != 0 {
            let node = self.kernel.control.state.panel_id().to_string();
            let key = connect_verdict_key(instance_id, connect_attempt, &node);
            // The berth read is adjudication input, not a place to wedge:
            // a store stuck here means the record cannot be decided now —
            // the caller replays.
            let parked = match tokio::time::timeout(
                VERDICT_OP_WINDOW,
                self.kernel
                    .persistence
                    .kv
                    .get_entity(CONNECT_VERDICT_ENTITY, &key),
            )
            .await
            {
                Ok(Ok(value)) => value,
                Ok(Err(_read_error)) => None,
                Err(_elapsed) => {
                    tracing::warn!(
                        %instance_id,
                        "parked verdict read exceeded its window; the record stays retryable"
                    );
                    return RecordOutcome::Retry;
                }
            };
            if let Some(value) = parked {
                if let Ok(parked) = serde_json::from_value::<PendingConnectVerdict>(value) {
                    error = Error::new(parked.failure.code, parked.failure.message);
                    phase = parked.failure.phase;
                }
            }
        }
        // Same for the explicit-stop check: a wedged state read must not
        // hang the record — treat "unknown" as no explicit stop and let
        // the state machine's own ownership rules decide.
        let explicit_stop = match tokio::time::timeout(
            VERDICT_OP_WINDOW,
            self.kernel.control.state.get(instance_id),
        )
        .await
        {
            Ok(Ok(Some(state))) => {
                state.version > 1 && state.desired == crate::state::DesiredState::Stopped
            }
            _ => false,
        };
        if explicit_stop {
            // A pristine state (nothing written since creation) whose
            // desired says Stopped is just the initial state, not an
            // explicit stop — it must not supersede the attempt's FIRST
            // verdict. Only a state somebody actually wrote may.
            return RecordOutcome::Superseded;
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
                    // A written state refused the verdict as stale — final.
                    // A PRISTINE column refused it only because nothing ever
                    // started there: that is no adjudication, and the verdict
                    // must stay parked for the next backfill (the next
                    // connect's start write makes the column accept it, and
                    // its owner's rules arbitrate then). An UNKNOWN column
                    // (the query failed) is not a written one either — the
                    // record stays retryable instead of being retired on a
                    // guess.
                    if !matches!(
                        self.state_column_is_pristine(instance_id).await,
                        Some(false)
                    ) {
                        RecordOutcome::Retry
                    } else {
                        RecordOutcome::Superseded
                    }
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

#[cfg(test)]
pub(crate) static DASHI_VERDICT_READ: tokio::sync::Notify = tokio::sync::Notify::const_new();
#[cfg(test)]
pub(crate) static DASHI_VERDICT_RESUME: tokio::sync::Notify = tokio::sync::Notify::const_new();
#[cfg(test)]
static DASHI_PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
