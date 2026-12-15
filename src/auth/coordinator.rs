use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rmcp::transport::auth::{
    AuthError as RmcpAuthError, AuthorizationCallback, AuthorizationManager, AuthorizationMetadata,
    AuthorizationRequest, AuthorizationSession, CredentialStore, OAuthClientConfig,
    OAuthTokenResponse, StoredCredentials,
};
use tokio::sync::Mutex;

#[cfg(test)]
use rmcp::transport::auth::OAuthHttpClient;

use crate::identity::InstanceId;
use crate::state::{AuthState, FailureInfo, FailurePhase, ServiceStateEvent, ServiceStateManager};

use super::client_credentials::{client_credentials_request, ClientCredential};
use super::token_request::{now_epoch_secs, TokenRequest};
use super::{
    AuthConfig, AuthCredentialKey, AuthError, AuthFlow, AuthMethod, AuthStatus, AuthStatusView,
    AuthorizationStart, ClientCredentialsAuthMethod, ClientSecret, KeyringClientSecretStore,
    KeyringCredentialStore, KeyringCredentials, KeyringPrivateKeyStore, KeyringStateStore,
    PrivateKey, SystemKeyring, ToolResultChallenge,
};

const AUTHORIZATION_STATE_TTL: Duration = Duration::from_secs(10 * 60);

/// Upper bound for a remembered `WWW-Authenticate` challenge. Real Bearer
/// challenges are short header values; anything larger is noise, not a hint.
const MAX_CHALLENGE_LEN: usize = 4096;
/// An in-flight browser authorization. `expected_state` is the CSRF state
/// issued at flow start: callbacks and timeout/denial recovery are bound to
/// it, so a stale listener cannot consume or cancel a newer authorization.
/// `restore_state` is the canonical auth state captured before the flow moved
/// to `Authorizing`; abandoning the flow restores it so the status does not
/// stick at "authorizing".
struct PendingAuthorization {
    session: AuthorizationSession,
    expected_state: Option<String>,
    restore_state: AuthState,
}

/// Stable keychain account component for dynamically registered clients. The
/// registered client id is only known after registration, so the credential
/// key uses this sentinel; the assigned id and tokens persist under it and
/// are reused on later connects without re-registering. Dynamic slots are
/// additionally isolated by the discovered issuer (an issuer component in the
/// key), which also makes them structurally distinct from any explicit
/// client_id slot; explicit configs are barred from the sentinel value itself.
use super::config::RESERVED_DYNAMIC_CLIENT_ID as DYNAMIC_CLIENT_KEY_ID;

#[derive(Clone)]
pub struct AuthCoordinator {
    keyring: SystemKeyring,
    state_manager: Arc<ServiceStateManager>,
    refresh_locks: Arc<Mutex<HashMap<InstanceId, Arc<Mutex<()>>>>>,
    /// Instances whose stored identity was rejected even after a refresh
    /// attempt: the login itself had completed earlier, so a plain "log in"
    /// repeat is not the obvious fix and guidance should say so. Cleared
    /// when a new login starts or completes. In-memory only.
    identity_rejections: Arc<Mutex<HashSet<InstanceId>>>,
    /// The sign-in challenge a tool result last carried, per instance, while
    /// no grant is configured: the session is open, protected tools need a
    /// login, and the status cannot say so (it reads `NotRequired`). Cleared
    /// once a grant exists, a login runs, the same tool answers without a
    /// challenge, or the instance goes away. In-memory only.
    tool_result_challenges: Arc<Mutex<HashMap<InstanceId, ToolResultChallenge>>>,
    /// Bearer challenge from the last real handshake, keyed by instance and
    /// the exact resource URL it was issued for. Feeds rmcp's reactive
    /// metadata discovery (the challenge's resource_metadata pointer beats
    /// well-known guessing). In-memory only: a fresh daemon discovers without
    /// a challenge until the next handshake supplies one. The raw header
    /// never leaves this map — only rmcp discovery consumes it.
    challenges: Arc<Mutex<HashMap<(InstanceId, String), String>>>,
    sessions: Arc<Mutex<HashMap<InstanceId, PendingAuthorization>>>,
    /// Bounded per-instance diagnostic trace of recent auth operations.
    traces: Arc<Mutex<HashMap<InstanceId, Vec<super::AuthTraceStep>>>>,
    #[cfg(test)]
    oauth_http_client: Option<Arc<dyn OAuthHttpClient>>,
}

impl std::fmt::Debug for AuthCoordinator {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AuthCoordinator")
    }
}

impl AuthCoordinator {
    pub fn new(state_manager: Arc<ServiceStateManager>) -> Result<Self, AuthError> {
        Self::with_keyring(SystemKeyring::new()?, state_manager)
    }

    fn with_keyring(
        keyring: SystemKeyring,
        state_manager: Arc<ServiceStateManager>,
    ) -> Result<Self, AuthError> {
        Ok(Self {
            keyring,
            state_manager,
            refresh_locks: Arc::new(Mutex::new(HashMap::new())),
            identity_rejections: Arc::new(Mutex::new(HashSet::new())),
            tool_result_challenges: Arc::new(Mutex::new(HashMap::new())),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            challenges: Arc::new(Mutex::new(HashMap::new())),
            traces: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            oauth_http_client: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_tests(
        keyring: SystemKeyring,
        state_manager: Arc<ServiceStateManager>,
    ) -> Result<Self, AuthError> {
        Self::with_keyring(keyring, state_manager)
    }

    #[cfg(test)]
    pub(crate) fn for_tests_with_oauth_http_client(
        keyring: SystemKeyring,
        oauth_http_client: Arc<dyn OAuthHttpClient>,
        state_manager: Arc<ServiceStateManager>,
    ) -> Result<Self, AuthError> {
        let mut coordinator = Self::with_keyring(keyring, state_manager)?;
        coordinator.oauth_http_client = Some(oauth_http_client);
        Ok(coordinator)
    }

    pub async fn status(&self, instance_id: InstanceId) -> AuthStatus {
        match self.state_manager.get(instance_id).await {
            Ok(Some(state)) => auth_status(&state.auth),
            Ok(None) => panic!("canonical service state missing for {instance_id}"),
            Err(error) => panic!("canonical service state read failed for {instance_id}: {error}"),
        }
    }

    /// Like [`status`](Self::status) but `None` when the canonical record is
    /// absent: call-time classification must never panic over a record a
    /// racy teardown dropped.
    pub(crate) async fn status_lenient(&self, instance_id: InstanceId) -> Option<AuthStatus> {
        self.state_manager
            .get(instance_id)
            .await
            .ok()
            .flatten()
            .map(|state| auth_status(&state.auth))
    }

    pub async fn status_view(&self, instance_id: InstanceId, auth: &AuthConfig) -> AuthStatusView {
        AuthStatusView {
            instance_id,
            status: self.status(instance_id).await,
            flow: auth_flow(auth),
            scopes: auth.scopes().to_vec(),
            required_scope: self.required_scope(instance_id).await,
            last_identity_rejected: self.identity_rejections.lock().await.contains(&instance_id),
            tool_result_challenge: self
                .tool_result_challenges
                .lock()
                .await
                .get(&instance_id)
                .cloned(),
            // Keyring presence needs the grant's base URL; the control plane
            // fills these in on top of this view.
            client_secret_stored: None,
            private_key_stored: None,
            trace: self
                .traces
                .lock()
                .await
                .get(&instance_id)
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// Append one diagnostic step to the per-instance auth trace. Bounded and
    /// in-memory: the trace is a debugging aid for the current session, not an
    /// audit log. Callers pass fixed step/outcome names; `detail` carries only
    /// endpoint hosts and error class names, never provider-supplied text,
    /// tokens, or secrets.
    pub(crate) async fn trace(
        &self,
        instance_id: InstanceId,
        operation: &'static str,
        step: &'static str,
        outcome: &'static str,
        detail: Option<String>,
    ) {
        const MAX_TRACE_STEPS: usize = 64;
        let mut traces = self.traces.lock().await;
        let steps = traces.entry(instance_id).or_default();
        if steps.len() >= MAX_TRACE_STEPS {
            let drain = steps.len() - MAX_TRACE_STEPS + 1;
            steps.drain(..drain);
        }
        steps.push(super::AuthTraceStep {
            ts_unix_ms: chrono::Utc::now().timestamp_millis(),
            operation: operation.to_string(),
            step: step.to_string(),
            outcome: outcome.to_string(),
            detail,
        });
    }

    /// Records that a completed login was rejected for good: the resource
    /// server refused a freshly refreshed token, or the authorization server
    /// refused to refresh the stored grant (`invalid_grant`). A missing login
    /// or a transient failure is never a rejection. The next login
    /// start/completion clears it.
    pub(crate) async fn note_identity_rejected(&self, instance_id: InstanceId) {
        self.identity_rejections.lock().await.insert(instance_id);
    }

    /// A completed tool result of this instance was refused with a Bearer
    /// challenge while no grant is configured. With a grant the auth status
    /// carries the same fact and this is not used.
    pub(crate) async fn note_tool_result_challenge(
        &self,
        instance_id: InstanceId,
        challenge: ToolResultChallenge,
    ) {
        self.tool_result_challenges
            .lock()
            .await
            .insert(instance_id, challenge);
    }

    /// The tool answered without a challenge: the sign-in it asked for is no
    /// longer pending. Another tool's answer says nothing about it.
    pub(crate) async fn clear_tool_result_challenge(&self, instance_id: InstanceId, tool: &str) {
        let mut challenges = self.tool_result_challenges.lock().await;
        if challenges
            .get(&instance_id)
            .is_some_and(|recorded| recorded.tool == tool)
        {
            challenges.remove(&instance_id);
        }
    }

    async fn clear_identity_rejection(&self, instance_id: InstanceId) {
        self.identity_rejections.lock().await.remove(&instance_id);
        self.tool_result_challenges
            .lock()
            .await
            .remove(&instance_id);
    }

    pub async fn set_status(&self, instance_id: InstanceId, status: AuthStatus) {
        let failure = (status == AuthStatus::Error).then(|| FailureInfo {
            phase: FailurePhase::Auth,
            code: crate::error::FailureCode::AuthFailed,
            retryable: true,
            message: "authentication failed".to_string(),
            since: chrono::Utc::now().timestamp(),
        });
        self.state_manager
            .dispatch(
                instance_id,
                ServiceStateEvent::AuthChanged(auth_state(status), failure),
                chrono::Utc::now().timestamp(),
            )
            .await
            .unwrap_or_else(|error| {
                panic!("canonical auth transition failed for {instance_id}: {error}")
            });
    }

    pub(crate) async fn mark_scope_upgrade_required(
        &self,
        instance_id: InstanceId,
        required_scope: Option<&str>,
    ) {
        self.state_manager
            .dispatch(
                instance_id,
                ServiceStateEvent::AuthChanged(
                    AuthState::ScopeUpgradeRequired {
                        required_scope: required_scope
                            .map(str::trim)
                            .filter(|scope| !scope.is_empty())
                            .map(ToString::to_string),
                    },
                    None,
                ),
                chrono::Utc::now().timestamp(),
            )
            .await
            .unwrap_or_else(|error| {
                panic!("canonical auth transition failed for {instance_id}: {error}")
            });
    }

    pub(crate) async fn required_scope(&self, instance_id: InstanceId) -> Option<String> {
        let state = match self.state_manager.get(instance_id).await {
            Ok(Some(state)) => state,
            Ok(None) => panic!("canonical service state missing for {instance_id}"),
            Err(error) => {
                panic!("canonical service state read failed for {instance_id}: {error}")
            }
        };
        match state.auth {
            AuthState::ScopeUpgradeRequired { required_scope } => required_scope,
            _ => None,
        }
    }

    pub(crate) fn auth_required(
        &self,
        instance_id: InstanceId,
        auth: &AuthConfig,
    ) -> super::AuthRequired {
        auth_required(instance_id, auth)
    }

    pub async fn initialize_status(
        &self,
        instance_id: InstanceId,
        auth: &AuthConfig,
        method: AuthMethod,
    ) {
        if !auth.is_none() {
            self.tool_result_challenges
                .lock()
                .await
                .remove(&instance_id);
        }
        let current = self.status(instance_id).await;
        // No grant = nothing to authenticate yet: the connection goes out
        // anonymous first, and a real challenge flips the status through
        // record_failure. A present grant (explicit or materialized by the
        // Auto sign-in click) always starts as "unauthenticated" — a stored
        // grant means a login is expected, not that the service is open.
        let target = if auth.is_none() || method == AuthMethod::None {
            AuthStatus::NotRequired
        } else if current == AuthStatus::NotRequired {
            AuthStatus::Unauthenticated
        } else {
            return;
        };
        self.set_status(instance_id, target).await;
    }

    pub async fn remove_status(&self, instance_id: InstanceId) {
        self.traces.lock().await.remove(&instance_id);
        self.refresh_locks.lock().await.remove(&instance_id);
        self.sessions.lock().await.remove(&instance_id);
        self.identity_rejections.lock().await.remove(&instance_id);
        self.tool_result_challenges
            .lock()
            .await
            .remove(&instance_id);
        self.challenges
            .lock()
            .await
            .retain(|(removed, _), _| removed != &instance_id);
    }

    pub async fn clear_statuses(&self) {
        self.refresh_locks.lock().await.clear();
        self.sessions.lock().await.clear();
        self.identity_rejections.lock().await.clear();
        self.tool_result_challenges.lock().await.clear();
        self.challenges.lock().await.clear();
        self.traces.lock().await.clear();
    }

    pub async fn retain_statuses(&self, instance_ids: &HashSet<InstanceId>) {
        self.refresh_locks
            .lock()
            .await
            .retain(|instance_id, _| instance_ids.contains(instance_id));
        self.sessions
            .lock()
            .await
            .retain(|instance_id, _| instance_ids.contains(instance_id));
        self.identity_rejections
            .lock()
            .await
            .retain(|instance_id| instance_ids.contains(instance_id));
        self.tool_result_challenges
            .lock()
            .await
            .retain(|instance_id, _| instance_ids.contains(instance_id));
        self.challenges
            .lock()
            .await
            .retain(|(instance_id, _), _| instance_ids.contains(instance_id));
        self.traces
            .lock()
            .await
            .retain(|instance_id, _| instance_ids.contains(instance_id));
    }

    pub fn credential_store(&self, key: &AuthCredentialKey) -> KeyringCredentialStore {
        KeyringCredentialStore::with_keyring(key, self.keyring.clone())
    }

    pub fn client_secret_store(&self, key: &AuthCredentialKey) -> KeyringClientSecretStore {
        KeyringClientSecretStore::with_keyring(key, self.keyring.clone())
    }

    pub fn private_key_store(&self, key: &AuthCredentialKey) -> KeyringPrivateKeyStore {
        KeyringPrivateKeyStore::with_keyring(key, self.keyring.clone())
    }

    pub fn state_store(&self, key: &AuthCredentialKey, ttl: Duration) -> KeyringStateStore {
        KeyringStateStore::with_keyring_and_ttl(key, self.keyring.clone(), ttl)
    }

    pub async fn save_client_secret(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
        secret: ClientSecret,
    ) -> Result<(), AuthError> {
        let key = credential_key(instance_id, base_url, auth, None)?;
        self.client_secret_store(&key).save(&secret).await
    }

    /// Removes a previously saved client secret. Only explicit identities
    /// carry user-supplied secrets, so a dynamic-identity config fails here
    /// exactly like it does on save.
    pub async fn clear_client_secret(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<(), AuthError> {
        let key = credential_key(instance_id, base_url, auth, None)?;
        self.client_secret_store(&key).clear().await
    }

    /// Whether the system keyring holds a client secret and a private key
    /// for this exact grant. Presence only — the values themselves are never
    /// exposed. Grants without an explicit identity slot (no grant, dynamic
    /// registration) cannot carry stored key material, so both are absent.
    /// A keyring that cannot be read leaves the answer unknown instead of
    /// failing: a presence probe must not break a status read, and the
    /// operation that really needs the key still reports the storage failure.
    pub async fn stored_keyring_credentials(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> KeyringCredentials {
        let Ok(key) = credential_key(instance_id, base_url, auth, None) else {
            return KeyringCredentials::ABSENT;
        };
        let client_secret = self
            .client_secret_store(&key)
            .load()
            .await
            .map(|value| value.is_some());
        let private_key = self
            .private_key_store(&key)
            .load()
            .await
            .map(|value| value.is_some());
        for error in [&client_secret, &private_key]
            .into_iter()
            .filter_map(|result| result.as_ref().err())
        {
            tracing::debug!(
                instance_id = %instance_id,
                error = %error,
                "OAuth keyring credential presence is unknown"
            );
        }
        KeyringCredentials {
            client_secret: client_secret.ok(),
            private_key: private_key.ok(),
        }
    }

    pub async fn save_private_key(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
        private_key: PrivateKey,
    ) -> Result<(), AuthError> {
        let key = credential_key(instance_id, base_url, auth, None)?;
        self.private_key_store(&key).save(&private_key).await
    }

    /// Removes a previously saved private key, keyed like the save.
    pub async fn clear_private_key(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<(), AuthError> {
        let key = credential_key(instance_id, base_url, auth, None)?;
        self.private_key_store(&key).clear().await
    }

    pub async fn begin_authorization(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<AuthorizationStart, AuthError> {
        let AuthConfig::OAuthAuthorizationCode(config) = auth else {
            return Err(AuthError::UnsupportedFlow);
        };
        validate_rmcp_resource(base_url, auth)?;

        let flow_lock = self.flow_lock(instance_id).await;
        let _flow_guard = flow_lock.lock().await;
        self.clear_identity_rejection(instance_id).await;
        // A retry supersedes the old browser flow. Its timeout must restore
        // the original status, not the transient Authorizing status.
        let previous = self.sessions.lock().await.remove(&instance_id);
        let restore_state = match previous {
            Some(pending) => pending.restore_state,
            None => self.current_auth_state(instance_id).await,
        };
        self.set_status(instance_id, AuthStatus::Authorizing).await;
        let result = async {
            // Dynamic slots are issuer-namespaced: resolve metadata before
            // keying (and reuse it on the manager, so discovery happens once).
            let (key, pre_resolution) = self
                .resolved_credential_key(instance_id, base_url, auth)
                .await
                .map_err(|error| {
                    map_keying_error(error, || AuthError::AuthorizationStartFailed)
                })?;
            let (mut manager, relaxed) = self.new_manager(base_url, &key, auth).await?;
            let resolution = match pre_resolution {
                Some(resolution) => resolution,
                None => self
                    .resolve_metadata(instance_id, base_url, &manager, relaxed.as_deref())
                    .await
                    .map_err(|error| {
                        tracing::warn!(
                            instance_id = %instance_id,
                            error = %error,
                            "OAuth metadata resolution failed"
                        );
                        AuthError::AuthorizationStartFailed
                    })?,
            };
            validate_authorization_code_client_auth_method(
                config.client_auth_method.clone(),
                &resolution.metadata,
            )?;
            if config.uses_dynamic_identity() {
                validate_dynamic_registration_trust(&resolution)?;
            }
            if config.client_metadata_url.is_some()
                && resolution
                    .metadata
                    .additional_fields
                    .get("client_id_metadata_document_supported")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true)
            {
                return Err(AuthError::InvalidConfig(
                    "authorization server does not advertise client_id_metadata_document_supported=true"
                        .to_string(),
                ));
            }
            manager.set_metadata(resolution.metadata);

            let mut request = AuthorizationRequest::new(&config.redirect_uri)
                .with_scopes(config.scopes.clone());
            if let Some(client_id) = config.client_id.as_deref() {
                request = request.with_preregistered_client(client_id);
                if !matches!(
                    config.client_auth_method,
                    super::AuthorizationCodeClientAuthMethod::None
                ) {
                    let secret = self
                        .client_secret_store(&key)
                        .load()
                        .await?
                        .ok_or(AuthError::MissingClientCredential)?;
                    request = request.with_client_secret(secret.expose());
                }
            } else if let Some(client_metadata_url) = config.client_metadata_url.as_deref() {
                request = request.with_client_metadata_url(client_metadata_url);
            } else if config.uses_dynamic_identity() {
                // No client identity: rmcp falls through to Dynamic Client
                // Registration at the discovered registration_endpoint.
                request = request.with_client_name("mcpstore");
            }
            let session = match AuthorizationSession::new(manager, request).await {
                Ok(session) => session,
                Err((_manager, error)) => {
                    tracing::warn!(
                        instance_id = %instance_id,
                        error = %error,
                        "OAuth client registration failed"
                    );
                    self.trace(
                        instance_id,
                        "authorize",
                        "registration",
                        "error",
                        Some(auth_error_class(&error)),
                    )
                    .await;
                    return Err(AuthError::AuthorizationStartFailed);
                }
            };

            let start = AuthorizationStart {
                instance_id,
                authorization_url: session.get_authorization_url().to_string(),
                scopes: config.scopes.clone(),
            };
            self.trace(
                instance_id,
                "authorize",
                "authorization_url",
                "ok",
                Some(host_of(&start.authorization_url)),
            )
            .await;
            self.sessions.lock().await.insert(
                instance_id,
                PendingAuthorization {
                    session,
                    expected_state: start.expected_state(),
                    restore_state,
                },
            );
            Ok(start)
        }
        .await;

        if result.is_err() {
            self.set_status(instance_id, AuthStatus::Error).await;
        }
        result
    }

    pub async fn complete_authorization(
        &self,
        instance_id: InstanceId,
        callback_url: &str,
    ) -> Result<(), AuthError> {
        let callback = AuthorizationCallback::from_redirect_url(callback_url)
            .map_err(|_| AuthError::CallbackRejected)?;
        self.complete_authorization_callback(
            instance_id,
            &callback.code,
            &callback.csrf_token,
            callback.issuer.as_deref(),
        )
        .await
    }

    pub async fn complete_authorization_callback(
        &self,
        instance_id: InstanceId,
        code: &str,
        state: &str,
        issuer: Option<&str>,
    ) -> Result<(), AuthError> {
        let flow_lock = self.flow_lock(instance_id).await;
        let _flow_guard = flow_lock.lock().await;
        let pending = self.sessions.lock().await.remove(&instance_id);
        let Some(pending) = pending else {
            // No pending flow (never begun, already completed, or abandoned):
            // reject without touching the status, so a duplicate browser
            // request cannot stomp the state a completed flow just recorded.
            return Err(AuthError::CallbackRejected);
        };
        if pending.expected_state.is_some() && pending.expected_state.as_deref() != Some(state) {
            // Wrong generation (stale listener, wrong service on a shared
            // port): put the pending flow back untouched so the legitimate
            // callback can still complete.
            self.sessions.lock().await.insert(instance_id, pending);
            return Err(AuthError::CallbackRejected);
        }

        match pending
            .session
            .handle_callback_with_issuer(code, state, issuer)
            .await
        {
            Ok(_) => {
                self.trace(instance_id, "callback", "token", "ok", None)
                    .await;
                self.clear_identity_rejection(instance_id).await;
                self.set_status(instance_id, AuthStatus::Authenticated)
                    .await;
                Ok(())
            }
            Err(_) => {
                self.trace(instance_id, "callback", "token", "rejected", None)
                    .await;
                self.set_status(instance_id, AuthStatus::Unauthenticated)
                    .await;
                Err(AuthError::CallbackRejected)
            }
        }
    }

    /// Recovers a pending browser authorization after a listener timeout or a
    /// provider denial. Generation-bound: `expected_state` must match the
    /// state issued when the flow began, so a stale abandon can never cancel
    /// a newer authorization. Restores the auth state captured at flow start;
    /// a flow that already completed or was reset elsewhere is left untouched.
    pub(crate) async fn abandon_authorization(
        &self,
        instance_id: InstanceId,
        expected_state: Option<&str>,
    ) {
        let flow_lock = self.flow_lock(instance_id).await;
        let _flow_guard = flow_lock.lock().await;
        let pending = self.sessions.lock().await.remove(&instance_id);
        let Some(pending) = pending else {
            return; // no pending flow: nothing to recover
        };
        if pending.expected_state.as_deref() != expected_state {
            // Stale abandonment aimed at an older flow: restore the entry.
            self.sessions.lock().await.insert(instance_id, pending);
            return;
        }
        let current = match self.state_manager.get(instance_id).await {
            Ok(Some(state)) => state.auth,
            // Racy teardown dropped the record; nothing left to recover.
            Ok(None) | Err(_) => return,
        };
        if !matches!(current, AuthState::Authorizing) {
            return;
        }
        self.state_manager
            .dispatch(
                instance_id,
                ServiceStateEvent::AuthChanged(pending.restore_state, None),
                chrono::Utc::now().timestamp(),
            )
            .await
            .unwrap_or_else(|error| {
                panic!("canonical auth transition failed for {instance_id}: {error}")
            });
    }

    async fn current_auth_state(&self, instance_id: InstanceId) -> AuthState {
        match self.state_manager.get(instance_id).await {
            Ok(Some(state)) => state.auth,
            Ok(None) | Err(_) => AuthState::Unauthenticated,
        }
    }

    pub async fn refresh(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<(), AuthError> {
        self.refresh_http_authorization(instance_id, base_url, auth)
            .await
            .map(|_| ())
    }

    pub(crate) async fn refresh_http_authorization(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<AuthorizationManager, AuthError> {
        validate_rmcp_resource(base_url, auth)?;
        let flow_lock = self.flow_lock(instance_id).await;
        let _flow_guard = flow_lock.lock().await;
        self.set_status(instance_id, AuthStatus::Refreshing).await;
        // Only the authorization server's definitive answer (`invalid_grant`)
        // counts; a missing login or a transient failure does not.
        let mut refresh_token_rejected = false;
        let result: Result<AuthorizationManager, AuthError> = async {
            match auth {
                AuthConfig::OAuthAuthorizationCode(config) => {
                    let (key, pre_resolution) = self
                        .resolved_credential_key(instance_id, base_url, auth)
                        .await
                        .map_err(|error| map_keying_error(error, || AuthError::RefreshFailed))?;
                    let (mut manager, relaxed) = self.new_manager(base_url, &key, auth).await?;
                    match pre_resolution {
                        // Dynamic slot: metadata (and issuer) already known.
                        Some(resolution) => {
                            validate_authorization_code_client_auth_method(
                                config.client_auth_method.clone(),
                                &resolution.metadata,
                            )
                            .map_err(|_| AuthError::RefreshFailed)?;
                            manager.set_metadata(resolution.metadata);
                        }
                        None if !matches!(
                            config.client_auth_method,
                            super::AuthorizationCodeClientAuthMethod::None
                        ) =>
                        {
                            let resolution = self
                                .resolve_metadata(
                                    instance_id,
                                    base_url,
                                    &manager,
                                    relaxed.as_deref(),
                                )
                                .await
                                .map_err(|_| AuthError::RefreshFailed)?;
                            validate_authorization_code_client_auth_method(
                                config.client_auth_method.clone(),
                                &resolution.metadata,
                            )?;
                            manager.set_metadata(resolution.metadata);
                        }
                        None => {}
                    }
                    if !self
                        .initialize_manager_from_store(&mut manager, &key)
                        .await
                        .map_err(|_| AuthError::RefreshFailed)?
                    {
                        Err(AuthError::RefreshFailed)
                    } else {
                        match manager.refresh_token().await {
                            Ok(_) => {
                                self.trace(instance_id, "refresh", "token", "ok", None)
                                    .await;
                            }
                            Err(error) => {
                                refresh_token_rejected =
                                    matches!(error, RmcpAuthError::TokenRefreshRejected(_));
                                self.trace(
                                    instance_id,
                                    "refresh",
                                    "token",
                                    "error",
                                    refresh_token_rejected.then(|| "invalid_grant".to_string()),
                                )
                                .await;
                                return Err(AuthError::RefreshFailed);
                            }
                        }
                        Ok(manager)
                    }
                }
                AuthConfig::OAuthClientCredentials(_) => {
                    self.authenticate_client_credentials(instance_id, base_url, auth)
                        .await
                }
                AuthConfig::OAuthJwtBearer(_) => {
                    self.authenticate_jwt_bearer(instance_id, base_url, auth)
                        .await
                }
                AuthConfig::None => Err(AuthError::UnsupportedFlow),
            }
        }
        .await;

        match result {
            Ok(manager) => {
                self.set_status(instance_id, AuthStatus::Authenticated)
                    .await;
                Ok(manager)
            }
            Err(error) => {
                self.invalidate_authorization(instance_id, base_url, auth)
                    .await;
                if refresh_token_rejected {
                    self.note_identity_rejected(instance_id).await;
                }
                Err(error)
            }
        }
    }

    /// Drops the stored grant and returns the instance to `Unauthenticated`.
    /// Every refresh failure lands here, transient ones included, so the
    /// caller decides whether a rejection happened and calls
    /// [`Self::note_identity_rejected`] itself.
    pub(crate) async fn invalidate_authorization(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) {
        self.clear_tokens(instance_id, base_url, auth).await.ok();
        self.sessions.lock().await.remove(&instance_id);
        self.set_status(instance_id, AuthStatus::Unauthenticated)
            .await;
    }

    pub async fn begin_scope_upgrade(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
        required_scope: &str,
    ) -> Result<AuthorizationStart, AuthError> {
        let AuthConfig::OAuthAuthorizationCode(config) = auth else {
            return Err(AuthError::UnsupportedFlow);
        };
        validate_rmcp_resource(base_url, auth)?;
        let flow_lock = self.flow_lock(instance_id).await;
        let _flow_guard = flow_lock.lock().await;
        self.trace(
            instance_id,
            "scope_upgrade",
            "start",
            "ok",
            Some(required_scope.to_string()),
        )
        .await;
        let (key, pre_resolution) = self
            .resolved_credential_key(instance_id, base_url, auth)
            .await
            .map_err(|error| map_keying_error(error, || AuthError::AuthorizationStartFailed))?;
        let (mut manager, relaxed) = self.new_manager(base_url, &key, auth).await?;
        let resolution = match pre_resolution {
            Some(resolution) => resolution,
            None => self
                .resolve_metadata(instance_id, base_url, &manager, relaxed.as_deref())
                .await
                .map_err(|_| AuthError::AuthorizationStartFailed)?,
        };
        validate_authorization_code_client_auth_method(
            config.client_auth_method.clone(),
            &resolution.metadata,
        )?;
        manager.set_metadata(resolution.metadata);
        if !self
            .initialize_manager_from_store(&mut manager, &key)
            .await
            .map_err(|_| AuthError::AuthorizationStartFailed)?
        {
            return Err(AuthError::Required(auth_required(instance_id, auth)));
        }
        // rmcp's configure_client_id (the stored-identity path) rebuilds the
        // oauth2 client with the base URL as redirect_uri — against a strict
        // AS the upgrade authorize request would point at the resource URL
        // and be rejected. Point it back at the registered callback, keeping
        // a stored confidential-client secret.
        let (stored_client_id, _) = manager
            .get_credentials()
            .await
            .map_err(|_| AuthError::AuthorizationStartFailed)?;
        let mut client_config =
            OAuthClientConfig::new(stored_client_id, config.redirect_uri.clone());
        // Keep the manager's current application type, matching the engine's
        // own stored-identity path (configure_client_id).
        client_config.application_type = None;
        if !matches!(
            config.client_auth_method,
            super::AuthorizationCodeClientAuthMethod::None
        ) {
            let secret = self
                .client_secret_store(&key)
                .load()
                .await
                .map_err(|_| AuthError::AuthorizationStartFailed)?
                .ok_or(AuthError::MissingClientCredential)?;
            client_config = client_config.with_client_secret(secret.expose());
        }
        manager
            .configure_client(client_config)
            .map_err(|_| AuthError::AuthorizationStartFailed)?;
        let authorization_url = manager
            .request_scope_upgrade(required_scope)
            .await
            .map_err(|_| AuthError::AuthorizationStartFailed)?;
        let session = AuthorizationSession::for_scope_upgrade(
            manager,
            authorization_url.clone(),
            &config.redirect_uri,
        );
        let mut scopes = config.scopes.clone();
        scopes.extend(required_scope.split_whitespace().map(ToString::to_string));
        scopes.sort();
        scopes.dedup();
        let start = AuthorizationStart {
            instance_id,
            authorization_url,
            scopes,
        };
        // An abandoned scope upgrade must fall back to the upgrade-required
        // prompt (the scope is still missing), not to plain "authorizing".
        self.sessions.lock().await.insert(
            instance_id,
            PendingAuthorization {
                session,
                expected_state: start.expected_state(),
                restore_state: AuthState::ScopeUpgradeRequired {
                    required_scope: Some(required_scope.trim().to_string()),
                },
            },
        );
        self.set_status(instance_id, AuthStatus::Authorizing).await;
        Ok(start)
    }

    pub async fn logout(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<(), AuthError> {
        if auth.is_none() {
            return Err(AuthError::UnsupportedFlow);
        }
        let flow_lock = self.flow_lock(instance_id).await;
        let _flow_guard = flow_lock.lock().await;
        let (key, _) = self
            .resolved_credential_key(instance_id, base_url, auth)
            .await
            .map_err(|error| map_keying_error(error, || AuthError::ProviderFailure))?;
        self.credential_store(&key)
            .clear()
            .await
            .map_err(|_| AuthError::ProviderFailure)?;
        self.state_store(&key, AUTHORIZATION_STATE_TTL)
            .clear()
            .await?;
        self.sessions.lock().await.remove(&instance_id);
        self.trace(instance_id, "logout", "credentials", "cleared", None)
            .await;
        self.set_status(instance_id, AuthStatus::Unauthenticated)
            .await;
        Ok(())
    }

    pub(crate) async fn prepare_http_authorization(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<AuthorizationManager, AuthError> {
        validate_rmcp_resource(base_url, auth)?;
        let (key, pre_resolution) = self
            .resolved_credential_key(instance_id, base_url, auth)
            .await
            .map_err(|error| map_keying_error(error, || AuthError::ProviderFailure))?;
        let (mut manager, relaxed) = self.new_manager(base_url, &key, auth).await?;
        if let (AuthConfig::OAuthAuthorizationCode(config), Some(resolution)) =
            (auth, &pre_resolution)
        {
            // Dynamic slot: metadata (and issuer) already known.
            validate_authorization_code_client_auth_method(
                config.client_auth_method.clone(),
                &resolution.metadata,
            )
            .map_err(|_| AuthError::ProviderFailure)?;
            manager.set_metadata(resolution.metadata.clone());
        }
        let initialized = match self.initialize_manager_from_store(&mut manager, &key).await {
            Ok(initialized) => initialized,
            Err(_) => {
                self.trace(instance_id, "prepare", "store", "error", None)
                    .await;
                return Err(AuthError::ProviderFailure);
            }
        };
        self.trace(
            instance_id,
            "prepare",
            "store",
            if initialized { "ok" } else { "empty" },
            None,
        )
        .await;

        if initialized {
            if let AuthConfig::OAuthAuthorizationCode(config) = auth {
                if pre_resolution.is_none() {
                    let resolution = self
                        .resolve_metadata(instance_id, base_url, &manager, relaxed.as_deref())
                        .await
                        .map_err(|_| AuthError::ProviderFailure)?;
                    validate_authorization_code_client_auth_method(
                        config.client_auth_method.clone(),
                        &resolution.metadata,
                    )?;
                    manager.set_metadata(resolution.metadata);
                }
            }
            match manager.get_access_token().await {
                Ok(_) => {
                    self.trace(instance_id, "prepare", "token", "ok", None)
                        .await;
                    self.set_status(instance_id, AuthStatus::Authenticated)
                        .await;
                    return Ok(manager);
                }
                Err(RmcpAuthError::AuthorizationRequired) => {
                    self.trace(
                        instance_id,
                        "prepare",
                        "token",
                        "authorization_required",
                        None,
                    )
                    .await;
                    self.credential_store(&key)
                        .clear()
                        .await
                        .map_err(|_| AuthError::ProviderFailure)?;
                }
                Err(_) => return Err(AuthError::ProviderFailure),
            }
        }

        if matches!(
            auth,
            AuthConfig::OAuthClientCredentials(_) | AuthConfig::OAuthJwtBearer(_)
        ) {
            let manager = match auth {
                AuthConfig::OAuthClientCredentials(_) => {
                    self.authenticate_client_credentials(instance_id, base_url, auth)
                        .await?
                }
                AuthConfig::OAuthJwtBearer(_) => {
                    self.authenticate_jwt_bearer(instance_id, base_url, auth)
                        .await?
                }
                _ => unreachable!("matched above"),
            };
            self.set_status(instance_id, AuthStatus::Authenticated)
                .await;
            return Ok(manager);
        }

        self.set_status(instance_id, AuthStatus::Unauthenticated)
            .await;
        Err(AuthError::Required(auth_required(instance_id, auth)))
    }

    /// Client-credentials grant. The keyring credential is read first, so a
    /// missing value fails before any request goes out.
    async fn authenticate_client_credentials(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<AuthorizationManager, AuthError> {
        let AuthConfig::OAuthClientCredentials(config) = auth else {
            return Err(AuthError::UnsupportedFlow);
        };
        let key = credential_key(instance_id, base_url, auth, None)?;
        let credential = match config.client_auth_method {
            ClientCredentialsAuthMethod::ClientSecretPost => ClientCredential::Secret(
                self.client_secret_store(&key)
                    .load()
                    .await?
                    .ok_or(AuthError::MissingClientCredential)?
                    .expose()
                    .to_string(),
            ),
            ClientCredentialsAuthMethod::PrivateKeyJwt => ClientCredential::PrivateKey(
                self.private_key_store(&key)
                    .load()
                    .await?
                    .ok_or(AuthError::MissingClientCredential)?
                    .expose()
                    .to_vec(),
            ),
        };
        let (mut manager, relaxed) = self.new_manager(base_url, &key, auth).await?;
        let resolution = self
            .resolve_metadata(instance_id, base_url, &manager, relaxed.as_deref())
            .await
            .map_err(|_| AuthError::ProviderFailure)?;
        manager.set_metadata(resolution.metadata.clone());
        let resource = config
            .resource
            .clone()
            .unwrap_or_else(|| base_url.to_string());
        let request =
            client_credentials_request(config, credential, &resolution.metadata, &resource)?;
        let token = self
            .request_token(instance_id, "client_credentials", request)
            .await?;
        self.credential_store(&key)
            .save(machine_grant(&config.client_id, &config.scopes, token))
            .await
            .map_err(|_| AuthError::ProviderFailure)?;
        Ok(manager)
    }

    /// RFC 7523 jwt-bearer exchange (cross-app access): mint an ID-JAG with
    /// the keyring signing key, POST it to the configured token endpoint, and
    /// write the returned token into the credential store so the manager's
    /// stored-credential path serves it. Refresh re-mints — the assertion is
    /// deliberately short-lived, so there is no refresh-token chain.
    async fn authenticate_jwt_bearer(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<AuthorizationManager, AuthError> {
        let AuthConfig::OAuthJwtBearer(config) = auth else {
            return Err(AuthError::UnsupportedFlow);
        };
        let key = credential_key(instance_id, base_url, auth, None)?;
        let (mut manager, relaxed) = self.new_manager(base_url, &key, auth).await?;
        let resolution = self
            .resolve_metadata(instance_id, base_url, &manager, relaxed.as_deref())
            .await
            .map_err(|_| AuthError::ProviderFailure)?;
        manager.set_metadata(resolution.metadata.clone());
        let private_key = self
            .private_key_store(&key)
            .load()
            .await?
            .ok_or(AuthError::MissingClientCredential)?;
        let audience = config
            .audience
            .clone()
            .or_else(|| resolution.metadata.issuer.clone())
            .unwrap_or_else(|| base_url.to_string());
        let resource = config
            .resource
            .clone()
            .unwrap_or_else(|| base_url.to_string());
        let client_secret = match config.client_auth_method {
            super::AuthorizationCodeClientAuthMethod::None => None,
            _ => Some(
                self.client_secret_store(&key)
                    .load()
                    .await?
                    .ok_or(AuthError::MissingClientCredential)?,
            ),
        };
        let assertion =
            super::jwt_bearer::mint_id_jag(config, private_key.expose(), &audience, &resource)?;
        self.trace(instance_id, "jwt_bearer", "assertion", "ok", None)
            .await;
        let request = super::jwt_bearer::token_request(
            config,
            &config.token_endpoint,
            &assertion,
            &resource,
            client_secret.as_ref().map(|secret| secret.expose()),
        )?;
        let token = self
            .request_token(instance_id, "jwt_bearer", request)
            .await?;
        self.credential_store(&key)
            .save(machine_grant(&config.client_id, &config.scopes, token))
            .await
            .map_err(|_| AuthError::ProviderFailure)?;
        Ok(manager)
    }

    /// Sends a non-interactive token request and records the outcome. A
    /// rejection keeps the endpoint host, HTTP status, and OAuth error code —
    /// never the provider's text.
    async fn request_token(
        &self,
        instance_id: InstanceId,
        operation: &'static str,
        request: TokenRequest,
    ) -> Result<OAuthTokenResponse, AuthError> {
        let host = host_of(&request.endpoint);
        let token = match request.send().await {
            Ok(token) => token,
            Err(error) => {
                let detail = match &error {
                    AuthError::TokenRequestRejected { status, code } => Some(match code {
                        Some(code) => format!("{host} {status} {code}"),
                        None => format!("{host} {status}"),
                    }),
                    _ => Some(host),
                };
                self.trace(instance_id, operation, "token", "error", detail)
                    .await;
                return Err(error);
            }
        };
        self.trace(instance_id, operation, "token", "ok", Some(host))
            .await;
        Ok(token)
    }

    /// Per-instance gate for the auth flows that mutate the pending session
    /// and the auth status (begin/complete/abandon/refresh/logout). Held
    /// across the whole operation so their check-then-act sequences cannot
    /// interleave; a stale timeout/denial and a completing callback therefore
    /// observe a coherent session-and-status pair.
    async fn flow_lock(&self, instance_id: InstanceId) -> Arc<Mutex<()>> {
        let mut locks = self.refresh_locks.lock().await;
        Arc::clone(
            locks
                .entry(instance_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Remember the Bearer challenge carried by a real handshake response,
    /// keyed by instance and the exact resource URL it was issued for, so
    /// later metadata discovery follows the server's own resource_metadata
    /// pointer instead of guessing well-known URLs. Non-Bearer challenges are
    /// not OAuth hints and are ignored.
    pub(crate) async fn remember_challenge(
        &self,
        instance_id: InstanceId,
        resource: &str,
        www_authenticate: &str,
    ) {
        if !is_bearer_challenge(www_authenticate) {
            return;
        }
        self.challenges.lock().await.insert(
            (instance_id, resource.to_string()),
            www_authenticate.to_string(),
        );
    }

    /// The challenge remembered for this exact instance and resource, if any.
    /// `None` on a fresh start or after the resource changed — discovery then
    /// proceeds without a challenge hint.
    pub(crate) async fn remembered_challenge(
        &self,
        instance_id: InstanceId,
        resource: &str,
    ) -> Option<String> {
        self.challenges
            .lock()
            .await
            .get(&(instance_id, resource.to_string()))
            .cloned()
    }

    /// Metadata resolution that prefers the challenge remembered from the
    /// last real handshake (its resource_metadata pointer outranks
    /// well-known guessing). Without a cached challenge this is plain
    /// discovery, matching the pre-challenge behavior. When the manager was
    /// built with the path-scoped relaxation, the wrapper inside it already
    /// handled issuer-mismatched documents; this only restores the true
    /// advertised issuer on the resolution so RFC 9207 `iss` validation and
    /// issuer-keyed credential slots see the issuer the AS actually sends.
    async fn resolve_metadata(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        manager: &AuthorizationManager,
        relaxed: Option<&super::path_scoped::RelaxedDiscoveryState>,
    ) -> Result<rmcp::transport::auth::AuthorizationMetadataResolution, RmcpAuthError> {
        let challenge = self.remembered_challenge(instance_id, base_url).await;
        let mut resolution = match manager
            .resolve_metadata_from_challenge(challenge.as_deref())
            .await
        {
            Ok(resolution) => {
                self.trace(
                    instance_id,
                    "metadata",
                    "discovery",
                    "ok",
                    Some(host_of(&resolution.metadata.token_endpoint)),
                )
                .await;
                resolution
            }
            Err(error) => {
                self.trace(
                    instance_id,
                    "metadata",
                    "discovery",
                    "error",
                    Some(auth_error_class(&error)),
                )
                .await;
                return Err(error);
            }
        };
        if let Some(state) = relaxed {
            if state.apply_correction(&mut resolution.metadata).await {
                tracing::info!(
                    target: "mcpstore::auth",
                    instance_id = %instance_id,
                    "path-scoped authorization server metadata accepted; true issuer restored for the session"
                );
                self.trace(
                    instance_id,
                    "metadata",
                    "issuer",
                    "path_scoped_relaxed",
                    None,
                )
                .await;
            }
        }
        Ok(resolution)
    }

    async fn bare_manager(
        &self,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<
        (
            AuthorizationManager,
            Option<Arc<super::path_scoped::RelaxedDiscoveryState>>,
        ),
        AuthError,
    > {
        if allow_path_scoped_issuer(auth) {
            let (client, state) =
                super::path_scoped::build(base_url).map_err(AuthError::InvalidConfig)?;
            let manager = AuthorizationManager::new_with_oauth_http_client(base_url, client)
                .await
                .map_err(|_| AuthError::ProviderFailure)?;
            return Ok((manager, Some(state)));
        }
        #[cfg(test)]
        let manager = match self.oauth_http_client.as_ref() {
            Some(client) => {
                AuthorizationManager::new_with_oauth_http_client(base_url, Arc::clone(client)).await
            }
            None => AuthorizationManager::new(base_url).await,
        };
        #[cfg(not(test))]
        let manager = AuthorizationManager::new(base_url).await;
        manager
            .map(|manager| (manager, None))
            .map_err(|_| AuthError::ProviderFailure)
    }

    async fn new_manager(
        &self,
        base_url: &str,
        key: &AuthCredentialKey,
        auth: &AuthConfig,
    ) -> Result<
        (
            AuthorizationManager,
            Option<Arc<super::path_scoped::RelaxedDiscoveryState>>,
        ),
        AuthError,
    > {
        let (mut manager, relaxed) = self.bare_manager(base_url, auth).await?;
        manager.set_credential_store(self.credential_store(key));
        manager.set_state_store(self.state_store(key, AUTHORIZATION_STATE_TTL));
        Ok((manager, relaxed))
    }

    /// Restores stored credentials into a manager built by [`Self::new_manager`].
    ///
    /// On success the manager keeps sending the granted `scope` on
    /// refresh-token requests, as rmcp did before 3.11. RFC 6749 §6 makes the
    /// parameter optional, but providers that require it — Azure AD v2, for
    /// one — reject a refresh without it.
    async fn initialize_manager_from_store(
        &self,
        manager: &mut AuthorizationManager,
        key: &AuthCredentialKey,
    ) -> Result<bool, RmcpAuthError> {
        if !manager.initialize_from_store().await? {
            return Ok(false);
        }
        let granted_scopes = self
            .credential_store(key)
            .load()
            .await?
            .map(|stored| stored.granted_scopes)
            .unwrap_or_default();
        manager.set_refresh_scopes(granted_scopes);
        Ok(true)
    }

    /// Credential slot key plus metadata resolved ahead of manager
    /// construction. Dynamic registration slots carry the discovered issuer
    /// (per-issuer isolation, and structurally distinct from any explicit
    /// client_id slot); explicit identities keep legacy issuer-less keys so
    /// stored credentials from earlier versions keep resolving. The
    /// resolution, when present, can be handed to the manager via
    /// `set_metadata` to avoid a second discovery round-trip.
    async fn resolved_credential_key(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<
        (
            AuthCredentialKey,
            Option<rmcp::transport::auth::AuthorizationMetadataResolution>,
        ),
        AuthError,
    > {
        let resolution = match auth {
            AuthConfig::OAuthAuthorizationCode(config) if config.uses_dynamic_identity() => {
                let (manager, relaxed) = self.bare_manager(base_url, auth).await?;
                Some(
                    self.resolve_metadata(instance_id, base_url, &manager, relaxed.as_deref())
                        .await
                        .map_err(|_| AuthError::ProviderFailure)?,
                )
            }
            _ => None,
        };
        let key = credential_key(
            instance_id,
            base_url,
            auth,
            resolution
                .as_ref()
                .and_then(|resolution| resolution.metadata.issuer.as_deref()),
        )?;
        Ok((key, resolution))
    }

    async fn clear_tokens(
        &self,
        instance_id: InstanceId,
        base_url: &str,
        auth: &AuthConfig,
    ) -> Result<(), AuthError> {
        let (key, _) = self
            .resolved_credential_key(instance_id, base_url, auth)
            .await
            .map_err(|error| map_keying_error(error, || AuthError::ProviderFailure))?;
        self.credential_store(&key)
            .clear()
            .await
            .map_err(|_| AuthError::ProviderFailure)
    }
}

/// A grant obtained without a browser: no refresh token, the configured
/// scopes, and the time the token arrived (expiry checks derive from it).
fn machine_grant(
    client_id: &str,
    scopes: &[String],
    token: OAuthTokenResponse,
) -> StoredCredentials {
    StoredCredentials::new(
        client_id.to_string(),
        Some(token),
        scopes.to_vec(),
        Some(now_epoch_secs()),
    )
}

/// Host component of an endpoint URL for the auth trace. Only the host is
/// recorded — never paths, queries, or credential-bearing material.
fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| "<unparseable>".to_string())
}

/// Fixed classification of a discovery error for the auth trace. Provider
/// error text never enters the trace.
fn auth_error_class(error: &RmcpAuthError) -> String {
    match error {
        RmcpAuthError::AuthorizationServerMismatch { .. } => "issuer_mismatch",
        RmcpAuthError::AuthorizationServerMissingIssuer { .. } => "missing_issuer",
        RmcpAuthError::AuthorizationServersUnavailable { .. } => "servers_unavailable",
        RmcpAuthError::DiscoveryRequestFailed { .. } => "discovery_request_failed",
        RmcpAuthError::ProtectedResourceMetadataInvalid { .. } => "protected_resource_invalid",
        RmcpAuthError::PkceUnsupported => "pkce_unsupported",
        RmcpAuthError::NoAuthorizationSupport => "no_authorization_support",
        _ => "discovery_failed",
    }
    .to_string()
}

fn allow_path_scoped_issuer(auth: &AuthConfig) -> bool {
    matches!(
        auth,
        AuthConfig::OAuthAuthorizationCode(config) if config.allow_path_scoped_issuer
    )
}

fn validate_rmcp_resource(base_url: &str, auth: &AuthConfig) -> Result<(), AuthError> {
    if let AuthConfig::OAuthAuthorizationCode(config) = auth {
        if let Some(resource) = config.resource.as_deref() {
            if resource != base_url {
                return Err(AuthError::InvalidConfig(
                    "rmcp Authorization Code OAuth uses the MCP service URL as the resource; auth.resource must be omitted or equal to the service URL".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Verify the discovery result is trustworthy for Dynamic Client
/// Registration: the authorization server metadata must actually be
/// published (not the legacy synthesized-endpoint fallback) and must
/// advertise a registration_endpoint that is HTTPS (plain HTTP only for
/// loopback, so local mock/dev servers keep working).
fn validate_dynamic_registration_trust(
    resolution: &rmcp::transport::auth::AuthorizationMetadataResolution,
) -> Result<(), AuthError> {
    if !resolution.source.is_discovered() {
        return Err(AuthError::InvalidConfig(
            "authorization server metadata was not discovered; dynamic registration requires published OAuth metadata with a registration_endpoint (pre-register a client and set auth.client_id otherwise)"
                .to_string(),
        ));
    }
    let Some(registration_endpoint) = resolution.metadata.registration_endpoint.as_deref() else {
        return Err(AuthError::InvalidConfig(
            "authorization server does not advertise registration_endpoint; pre-register a client and set auth.client_id"
                .to_string(),
        ));
    };
    validate_registration_endpoint(registration_endpoint)
}

fn validate_registration_endpoint(value: &str) -> Result<(), AuthError> {
    let url = url::Url::parse(value).map_err(|_| {
        AuthError::InvalidConfig("registration_endpoint must be a valid URL".to_string())
    })?;
    let loopback = matches!(
        url.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("::1")
    );
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return Err(AuthError::InvalidConfig(format!(
            "registration_endpoint must be HTTPS (plain HTTP only for loopback), got {value}"
        )));
    }
    Ok(())
}

fn validate_authorization_code_client_auth_method(
    method: super::AuthorizationCodeClientAuthMethod,
    metadata: &AuthorizationMetadata,
) -> Result<(), AuthError> {
    let Some(methods) = metadata
        .additional_fields
        .get("token_endpoint_auth_methods_supported")
        .and_then(|value| value.as_array())
    else {
        if matches!(
            method,
            super::AuthorizationCodeClientAuthMethod::ClientSecretPost
        ) {
            return Err(AuthError::InvalidConfig(
                "rmcp cannot force Authorization Code client_secret_post when the authorization server does not advertise token_endpoint_auth_methods_supported".to_string(),
            ));
        }
        return Ok(());
    };

    let has_basic = methods
        .iter()
        .any(|value| value.as_str() == Some("client_secret_basic"));
    let has_post = methods
        .iter()
        .any(|value| value.as_str() == Some("client_secret_post"));

    let rmcp_method = if has_post && !has_basic {
        super::AuthorizationCodeClientAuthMethod::ClientSecretPost
    } else {
        super::AuthorizationCodeClientAuthMethod::ClientSecretBasic
    };

    match method {
        super::AuthorizationCodeClientAuthMethod::None => Ok(()),
        requested if requested == rmcp_method => Ok(()),
        requested => Err(AuthError::InvalidConfig(format!(
            "rmcp selects Authorization Code token endpoint authentication as {}; requested {} cannot be forced through the public API",
            auth_method_name(&rmcp_method),
            auth_method_name(&requested),
        ))),
    }
}

fn auth_method_name(method: &super::AuthorizationCodeClientAuthMethod) -> &'static str {
    match method {
        super::AuthorizationCodeClientAuthMethod::None => "none",
        super::AuthorizationCodeClientAuthMethod::ClientSecretBasic => "client_secret_basic",
        super::AuthorizationCodeClientAuthMethod::ClientSecretPost => "client_secret_post",
    }
}

/// Credential-keying errors that stem from the stored configuration (invalid
/// config, wrong flow) surface as themselves at every call site; transient
/// failures map to the operation-specific variant.
fn map_keying_error(error: AuthError, fallback: impl FnOnce() -> AuthError) -> AuthError {
    match error {
        error @ (AuthError::InvalidConfig(_) | AuthError::UnsupportedFlow) => error,
        _ => fallback(),
    }
}

pub(crate) fn credential_key(
    instance_id: InstanceId,
    base_url: &str,
    auth: &AuthConfig,
    issuer: Option<&str>,
) -> Result<AuthCredentialKey, AuthError> {
    let client_id = match auth {
        AuthConfig::None => return Err(AuthError::UnsupportedFlow),
        AuthConfig::OAuthAuthorizationCode(config) => {
            if config.uses_dynamic_identity() {
                DYNAMIC_CLIENT_KEY_ID.to_string()
            } else {
                config
                    .client_id
                    .clone()
                    .or_else(|| config.client_metadata_url.clone())
                    .ok_or_else(|| {
                        AuthError::InvalidConfig(
                            "configure auth.client_id or auth.client_metadata_url".to_string(),
                        )
                    })?
            }
        }
        AuthConfig::OAuthClientCredentials(config) => config.client_id.clone(),
        AuthConfig::OAuthJwtBearer(config) => config.client_id.clone(),
    };
    if matches!(
        auth,
        AuthConfig::OAuthAuthorizationCode(config) if config.uses_dynamic_identity()
    ) {
        // Dynamic slots are issuer-namespaced: every dynamic operation must be
        // keyed by the discovered issuer. There is deliberately no issuer-less
        // fallback — a missing issuer fails loudly instead of collapsing into
        // a slot an explicit client could share.
        let issuer = issuer.ok_or_else(|| {
            AuthError::InvalidConfig(
                "dynamic registration credentials must be keyed by the discovered issuer"
                    .to_string(),
            )
        })?;
        return Ok(AuthCredentialKey::with_issuer(
            instance_id,
            Some(auth.resource().unwrap_or(base_url).to_string()),
            auth.audience().map(ToString::to_string),
            client_id,
            auth.scopes().iter().cloned(),
            auth.credential_profile().map(ToString::to_string),
            Some(issuer.to_string()),
        ));
    }
    // Explicit identities keep the legacy issuer-less key shape so stored
    // credentials from earlier versions keep resolving byte-for-byte.
    Ok(AuthCredentialKey::new(
        instance_id,
        Some(auth.resource().unwrap_or(base_url).to_string()),
        auth.audience().map(ToString::to_string),
        client_id,
        auth.scopes().iter().cloned(),
        auth.credential_profile().map(ToString::to_string),
    ))
}

fn auth_status(state: &AuthState) -> AuthStatus {
    match state {
        AuthState::NotRequired => AuthStatus::NotRequired,
        AuthState::Unauthenticated => AuthStatus::Unauthenticated,
        AuthState::Authorizing => AuthStatus::Authorizing,
        AuthState::Authenticated => AuthStatus::Authenticated,
        AuthState::Refreshing => AuthStatus::Refreshing,
        AuthState::ScopeUpgradeRequired { .. } => AuthStatus::ScopeUpgradeRequired,
        AuthState::Failed => AuthStatus::Error,
    }
}

fn auth_state(status: AuthStatus) -> AuthState {
    match status {
        AuthStatus::NotRequired => AuthState::NotRequired,
        AuthStatus::Unauthenticated => AuthState::Unauthenticated,
        AuthStatus::Authorizing => AuthState::Authorizing,
        AuthStatus::Authenticated => AuthState::Authenticated,
        AuthStatus::Refreshing => AuthState::Refreshing,
        AuthStatus::ScopeUpgradeRequired => AuthState::ScopeUpgradeRequired {
            required_scope: None,
        },
        AuthStatus::Error => AuthState::Failed,
    }
}

#[cfg(test)]
pub(crate) fn test_state_manager() -> Arc<ServiceStateManager> {
    use crate::events::EventBus;
    use crate::kv::{memory_kv_store, KvLayerManager};

    Arc::new(ServiceStateManager::new(
        Arc::new(KvLayerManager::new(memory_kv_store(), "auth-test-state")),
        EventBus::with_history(10),
        crate::state::CONTROL_NODE_ID.to_string(),
    ))
}

/// Whether a `WWW-Authenticate` value is a Bearer challenge of a size worth
/// remembering — the only kind that is an OAuth hint.
pub(crate) fn is_bearer_challenge(www_authenticate: &str) -> bool {
    www_authenticate
        .split_ascii_whitespace()
        .next()
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("Bearer"))
        && www_authenticate.len() <= MAX_CHALLENGE_LEN
}

fn auth_flow(auth: &AuthConfig) -> Option<AuthFlow> {
    match auth {
        AuthConfig::None => None,
        AuthConfig::OAuthAuthorizationCode(_) => Some(AuthFlow::AuthorizationCode),
        AuthConfig::OAuthClientCredentials(_) => Some(AuthFlow::ClientCredentials),
        AuthConfig::OAuthJwtBearer(_) => Some(AuthFlow::JwtBearer),
    }
}

fn auth_required(instance_id: InstanceId, auth: &AuthConfig) -> super::AuthRequired {
    super::AuthRequired {
        instance_id,
        flow: auth_flow(auth).expect("OAuth auth config must have a flow"),
        scopes: auth.scopes().to_vec(),
    }
}
