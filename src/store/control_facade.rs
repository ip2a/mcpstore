use crate::auth::{AuthStatus, AuthStatusView, AuthorizationStart};
use crate::config::ScopeDescriptor;
use crate::store::prelude::*;
use serde_json::Value;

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
        self.record_failure_in_phase(instance_id, error, crate::state::FailurePhase::Recovery)
            .await
    }

    pub(crate) async fn record_failure_in_phase(
        &self,
        instance_id: InstanceId,
        error: &Error,
        phase: crate::state::FailurePhase,
    ) -> Result<()> {
        self.kernel
            .control
            .record_failure(self, instance_id, error, phase)
            .await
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
