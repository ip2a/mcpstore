use super::*;
use axum::{
    extract::{Path, Query, State},
    Json,
};
use mcpstore::{CallbackPage, InstanceId, MCPStore, OAuthCallbackOutcome, PendingOAuthCallback};
use serde::Deserialize;
use tokio::sync::oneshot;

const OAUTH_CALLBACK_TIMEOUT_SECS: u64 = 300;

/// OAuth callback (GET): the browser redirect carries `code/state/iss` plus `scope/agent_id` to locate the service.
#[derive(Deserialize)]
pub(super) struct AuthCallbackQuery {
    scope: Option<String>,
    agent_id: Option<String>,
    code: Option<String>,
    state: Option<String>,
    #[serde(rename = "iss")]
    issuer: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct AuthCallbackRequest {
    callback_url: String,
}

#[derive(Deserialize)]
pub(super) struct AuthClientSecretRequest {
    client_secret: String,
}

#[derive(Deserialize)]
pub(super) struct AuthPrivateKeyRequest {
    private_key_pem: String,
}

#[derive(Deserialize)]
pub(super) struct AuthScopeUpgradeRequest {
    required_scope: String,
}

pub(super) async fn service_auth_status(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    let auth = state
        .store
        .auth_status_view(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        "Auth status fetched successfully",
        json!({ "auth": auth }),
    ))
}

pub(super) async fn service_auth_start(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    let auth = state
        .store
        .auth_status_view(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    match auth.flow {
        Some(AuthFlow::AuthorizationCode) => {
            let callback_uri = state
                .store
                .authorization_callback_uri(instance_id)
                .await
                .map_err(ApiError::from_store)?
                .ok_or_else(|| {
                    ApiError::invalid_request("Authorization Code flow has no callback URI")
                })?;
            let endpoint = state.callback_ports.reserve(&callback_uri)
                .await
                .map_err(|reason| { tracing::warn!(%instance_id, stage="callback_bind", %reason, "OAuth start failed"); ApiError::invalid_request(reason) })?;
            let authorization = state
                .store
                .begin_authorization(instance_id)
                .await
                .map_err(|err| { tracing::warn!(%instance_id, stage="authorization_start", code=%err.code(), "OAuth start failed"); ApiError::from_store(err) })?;
            attach_callback(
                &state.store,
                instance_id,
                endpoint,
                authorization.expected_state(),
            )
            .await?;
            let auth = state
                .store
                .auth_status_view(instance_id)
                .await
                .map_err(ApiError::from_store)?;
            Ok(success(
                "Authorization started",
                json!({ "auth": auth, "authorization": authorization }),
            ))
        }
        Some(AuthFlow::ClientCredentials) => {
            state
                .store
                .refresh_authorization(instance_id)
                .await
                .map_err(ApiError::from_store)?;
            reconnect_authorized_service(&state, instance_id).await?;
            let auth = state
                .store
                .auth_status_view(instance_id)
                .await
                .map_err(ApiError::from_store)?;
            Ok(success(
                "Client credentials authorization succeeded",
                json!({ "auth": auth, "authorization": null }),
            ))
        }
        Some(AuthFlow::JwtBearer) => {
            state
                .store
                .refresh_authorization(instance_id)
                .await
                .map_err(ApiError::from_store)?;
            reconnect_authorized_service(&state, instance_id).await?;
            let auth = state
                .store
                .auth_status_view(instance_id)
                .await
                .map_err(ApiError::from_store)?;
            Ok(success(
                "JWT-bearer authorization succeeded",
                json!({ "auth": auth, "authorization": null }),
            ))
        }
        None => Err(ApiError::from_store(mcpstore::Error::from(
            mcpstore::AuthError::UnsupportedFlow,
        ))),
    }
}

pub(super) async fn service_auth_callback_get(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<AuthCallbackQuery>,
) -> ApiResult {
    let scope = parse_scope_ref(query.scope.as_deref(), query.agent_id.as_deref())?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    let code = query
        .code
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::missing_parameter("code"))?;
    let csrf_state = query
        .state
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::missing_parameter("state"))?;
    state
        .store
        .complete_authorization_callback(instance_id, code, csrf_state, query.issuer.as_deref())
        .await
        .map_err(ApiError::from_store)?;
    reconnect_authorized_service(&state, instance_id).await?;
    let auth = state
        .store
        .auth_status_view(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        "Authorization callback processed successfully",
        json!({ "auth": auth }),
    ))
}

pub(super) async fn service_auth_callback_post(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
    Json(payload): Json<AuthCallbackRequest>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    if payload.callback_url.trim().is_empty() {
        return Err(ApiError::invalid_parameter(
            "callback_url must not be empty",
            Some("callback_url"),
        ));
    }
    state
        .store
        .complete_authorization(instance_id, &payload.callback_url)
        .await
        .map_err(ApiError::from_store)?;
    reconnect_authorized_service(&state, instance_id).await?;
    let auth = state
        .store
        .auth_status_view(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        "Authorization callback processed successfully",
        json!({ "auth": auth }),
    ))
}

pub(super) async fn service_auth_refresh(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    state
        .store
        .refresh_authorization(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    reconnect_authorized_service(&state, instance_id).await?;
    let auth = state
        .store
        .auth_status_view(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        "Authorization refreshed successfully",
        json!({ "auth": auth }),
    ))
}

pub(super) async fn service_auth_logout(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    state
        .store
        .logout_authorization(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    let auth = state
        .store
        .auth_status_view(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success("Logged out successfully", json!({ "auth": auth })))
}

pub(super) async fn service_auth_save_client_secret(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
    Json(payload): Json<AuthClientSecretRequest>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    state
        .store
        .save_oauth_client_secret(instance_id, payload.client_secret)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        "Client secret saved securely",
        json!({ "stored": true }),
    ))
}

/// `DELETE /services/{name}/auth/client-secret` — removes the saved client
/// secret from the system keyring.
pub(super) async fn service_auth_clear_client_secret(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    state
        .store
        .clear_oauth_client_secret(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success("Client secret removed", json!({ "stored": false })))
}

pub(super) async fn service_auth_save_private_key(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
    Json(payload): Json<AuthPrivateKeyRequest>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    state
        .store
        .save_oauth_private_key(instance_id, payload.private_key_pem.into_bytes())
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        "Private key saved securely",
        json!({ "stored": true }),
    ))
}

/// `DELETE /services/{name}/auth/private-key` — removes the saved private
/// key from the system keyring.
pub(super) async fn service_auth_clear_private_key(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    state
        .store
        .clear_oauth_private_key(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success("Private key removed", json!({ "stored": false })))
}

pub(super) async fn service_auth_scope_upgrade(
    State(state): State<Arc<ApiState>>,
    Path(service_name): Path<String>,
    Query(query): Query<ScopeQuery>,
    Json(payload): Json<AuthScopeUpgradeRequest>,
) -> ApiResult {
    let scope = query.into_scope_ref()?;
    let instance_id = resolve_instance(&state, &service_name, &scope).await?;
    let callback_uri = state
        .store
        .authorization_callback_uri(instance_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or_else(|| {
            ApiError::invalid_request("Scope upgrade requires Authorization Code authentication")
        })?;
    let endpoint = state
        .callback_ports
        .reserve(&callback_uri)
        .await
        .map_err(|reason| {
            tracing::warn!(%instance_id, stage="callback_bind", %reason, "OAuth start failed");
            ApiError::invalid_request(reason)
        })?;
    let authorization = state
        .store
        .begin_scope_upgrade(instance_id, &payload.required_scope)
        .await
        .map_err(ApiError::from_store)?;
    attach_callback(
        &state.store,
        instance_id,
        endpoint,
        authorization.expected_state(),
    )
    .await?;
    let auth = state
        .store
        .auth_status_view(instance_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        "Scope upgrade authorization started",
        json!({ "auth": auth, "authorization": authorization }),
    ))
}

async fn attach_callback(
    store: &Arc<MCPStore>,
    instance_id: InstanceId,
    endpoint: Arc<super::callback_ports::Endpoint>,
    expected: Option<String>,
) -> Result<(), ApiError> {
    let subscription = endpoint.subscribe(
        expected.as_deref().unwrap_or_default(),
        std::time::Duration::from_secs(OAUTH_CALLBACK_TIMEOUT_SECS),
    );
    match subscription {
        Ok(rx) => {
            tracing::info!(%instance_id, stage="waiting_for_callback", "OAuth browser authorization started");
            spawn_oauth_callback_task(store.clone(), instance_id, expected, rx);
            Ok(())
        }
        Err(reason) => {
            store
                .abandon_authorization(instance_id, expected.as_deref())
                .await;
            Err(ApiError::internal(reason))
        }
    }
}

/// Settles a pending browser OAuth flow. The browser page is written only
/// after the token exchange, and timeout/denial recovery is generation-bound
/// to the CSRF state the flow was started with.
fn spawn_oauth_callback_task(
    store: Arc<MCPStore>,
    instance_id: InstanceId,
    expected_state: Option<String>,
    callback: oneshot::Receiver<PendingOAuthCallback>,
) {
    tokio::spawn(async move {
        let mut pending = match callback.await {
            Ok(pending) => pending,
            Err(_) => {
                // The dispatcher/relay dropped the flow (timeout, shutdown, or
                // replacement by a newer authorization): recover the state.
                tracing::warn!(
                    "OAuth callback delivery closed for instance {instance_id}; abandoning pending authorization"
                );
                store
                    .abandon_authorization(instance_id, expected_state.as_deref())
                    .await;
                return;
            }
        };
        let mut reconnect = false;
        let page = match &pending.outcome {
            OAuthCallbackOutcome::Authorized(callback) => {
                let completed = store
                    .complete_authorization_callback(
                        instance_id,
                        &callback.code,
                        &callback.state,
                        callback.issuer.as_deref(),
                    )
                    .await;
                if completed.is_err() {
                    // The error text is provider-controlled; never log it.
                    tracing::warn!("OAuth token exchange failed for instance {instance_id}");
                }
                reconnect = completed.is_ok();
                if reconnect {
                    CallbackPage::Complete
                } else {
                    CallbackPage::Failed
                }
            }
            OAuthCallbackOutcome::Denied { .. } => {
                // The denial code is provider-controlled; never log it.
                tracing::warn!("OAuth authorization denied for instance {instance_id}");
                store
                    .abandon_authorization(instance_id, expected_state.as_deref())
                    .await;
                CallbackPage::Denied
            }
        };
        let _ = pending.respond(page).await;
        if reconnect {
            store.disconnect_service(instance_id).await.ok();
            if let Err(error) = store.connect_service(instance_id).await {
                tracing::warn!(
                    "Reconnect after OAuth callback failed for instance {instance_id}: {error}"
                );
            }
        }
    });
}

pub(super) async fn reconnect_authorized_service(
    state: &Arc<ApiState>,
    instance_id: InstanceId,
) -> Result<(), ApiError> {
    state.store.disconnect_service(instance_id).await.ok();
    state
        .store
        .connect_service(instance_id)
        .await
        .map(|_| ())
        .map_err(ApiError::from_store)
}
