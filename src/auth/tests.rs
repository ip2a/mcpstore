use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::StatusCode;
use rmcp::model::ClientJsonRpcMessage;
use rmcp::transport::auth::{
    AuthError as RmcpAuthError, CredentialStore, StateStore, StoredAuthorizationState,
    StoredCredentials,
};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse,
};

use super::*;
use crate::identity::{ScopeRef, ServiceInstanceKey};
use crate::state::{AuthState, DesiredState, ServiceState};
use crate::transport::{McpStoreOAuthClient, ObservedHttpClient};

use super::coordinator::test_state_manager;

use super::test_support::{closed_keyring, test_keyring};

fn instance_id(name: &str) -> crate::identity::InstanceId {
    ServiceInstanceKey::new(name, ScopeRef::Store).instance_id()
}

fn credential_key(service_name: &str, scopes: &[&str], profile: Option<&str>) -> AuthCredentialKey {
    AuthCredentialKey::new(
        instance_id(service_name),
        Some("https://mcp.example/resource".to_string()),
        Some("https://api.example".to_string()),
        "client-1",
        scopes.iter().map(|scope| (*scope).to_string()),
        profile.map(str::to_string),
    )
}

fn stored_credentials() -> StoredCredentials {
    serde_json::from_value(serde_json::json!({
        "client_id": "client-1",
        "token_response": {
            "access_token": "access-secret-value",
            "token_type": "bearer",
            "expires_in": 3600,
            "refresh_token": "refresh-secret-value",
            "scope": "tools.read tools.call"
        },
        "granted_scopes": ["tools.read", "tools.call"],
        "token_received_at": 1_700_000_000
    }))
    .unwrap()
}

fn authorization_state(created_at: u64) -> StoredAuthorizationState {
    serde_json::from_value(serde_json::json!({
        "pkce_verifier": "pkce-secret-value",
        "csrf_token": "csrf-secret-value",
        "expected_issuer": "https://issuer.example",
        "require_issuer": true,
        "created_at": created_at
    }))
    .unwrap()
}

#[test]
fn auth_config_supports_all_declared_flows_without_secret_fields() {
    let values = [
        serde_json::json!({ "type": "none" }),
        serde_json::json!({
            "type": "oauth_authorization_code",
            "client_id": "client-1",
            "redirect_uri": "http://127.0.0.1:8787/oauth/callback",
            "scopes": ["tools.read"],
            "resource": "https://mcp.example/resource",
            "audience": "https://api.example",
            "credential_profile": "alice",
            "client_auth_method": "none"
        }),
        serde_json::json!({
            "type": "oauth_authorization_code",
            "client_metadata_url": "https://client.example/mcpstore.json",
            "redirect_uri": "http://127.0.0.1:8787/oauth/callback"
        }),
        serde_json::json!({
            "type": "oauth_client_credentials",
            "client_id": "machine-client",
            "scopes": ["tools.call"],
            "resource": "https://mcp.example/resource",
            "client_auth_method": "client_secret_post"
        }),
    ];

    for value in values {
        let config: AuthConfig = serde_json::from_value(value).unwrap();
        let serialized = serde_json::to_value(&config).unwrap();
        let object = serialized.as_object().unwrap();
        for secret_key in [
            "access_token",
            "refresh_token",
            "client_secret",
            "pkce_verifier",
            "csrf_token",
        ] {
            assert!(!object.contains_key(secret_key));
        }
    }
}

#[test]
fn auth_config_rejects_secret_fields() {
    for secret_field in [
        "access_token",
        "refresh_token",
        "client_secret",
        "pkce_verifier",
        "oauth_state",
    ] {
        let mut value = serde_json::json!({
            "type": "oauth_authorization_code",
            "client_id": "client-1",
            "redirect_uri": "http://127.0.0.1:8787/oauth/callback"
        });
        value.as_object_mut().unwrap().insert(
            secret_field.to_string(),
            serde_json::json!("must-not-be-accepted"),
        );
        assert!(serde_json::from_value::<AuthConfig>(value).is_err());
    }
}

#[test]
fn client_metadata_authorization_cannot_force_token_endpoint_authentication() {
    let config = serde_json::json!({
        "type": "oauth_authorization_code",
        "redirect_uri": "http://127.0.0.1:8787/oauth/callback",
        "client_metadata_url": "https://client.example/mcpstore.json",
        "client_auth_method": "client_secret_post"
    });

    let error = serde_json::from_value::<AuthConfig>(config).unwrap_err();
    assert!(error
        .to_string()
        .contains("client_auth_method requires a pre-registered auth.client_id"));
}

#[test]
fn auth_config_rejects_incomplete_or_empty_declarations() {
    let invalid = [
        serde_json::json!({
            "type": "oauth_authorization_code",
            "dynamic_client_registration": true,
            "scopes": [""]
        }),
        // A bare authorization-code grant is now legal (Auto registration).
        serde_json::json!({
            "type": "oauth_authorization_code",
            "client_id": "client-1",
            "client_metadata_url": "https://client.example/mcpstore.json"
        }),
        serde_json::json!({
            "type": "oauth_authorization_code",
            "client_metadata_url": "http://client.example/mcpstore.json"
        }),
        serde_json::json!({
            "type": "oauth_client_credentials",
            "client_id": " "
        }),
        serde_json::json!({
            "type": "oauth_client_credentials",
            "client_id": "machine-client",
            "resource": ""
        }),
    ];

    for value in invalid {
        assert!(serde_json::from_value::<AuthConfig>(value).is_err());
    }
}

#[test]
fn authorization_code_defaults_to_local_callback_with_client_metadata() {
    let config: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_metadata_url": "https://client.example/mcpstore.json",
        "redirect_uri": " "
    }))
    .unwrap();

    let AuthConfig::OAuthAuthorizationCode(config) = config else {
        panic!("expected authorization code config");
    };
    assert_eq!(config.redirect_uri, DEFAULT_OAUTH_REDIRECT_URI);
    assert_eq!(
        config.client_metadata_url.as_deref(),
        Some("https://client.example/mcpstore.json")
    );
}

#[test]
fn auth_status_serializes_as_snake_case() {
    let statuses = [
        (AuthStatus::NotRequired, "not_required"),
        (AuthStatus::Unauthenticated, "unauthenticated"),
        (AuthStatus::Authorizing, "authorizing"),
        (AuthStatus::Authenticated, "authenticated"),
        (AuthStatus::Refreshing, "refreshing"),
        (AuthStatus::Error, "error"),
    ];

    for (status, expected) in statuses {
        assert_eq!(serde_json::to_value(status).unwrap(), expected);
    }
}

#[test]
fn credential_identity_normalizes_scopes_and_isolates_security_domains() {
    let base = credential_key("alpha", &["tools.call", "tools.read"], Some("alice"));
    let reordered = credential_key("alpha", &["tools.read", "tools.call"], Some("alice"));
    let other_scope = credential_key("alpha", &["tools.read"], Some("alice"));
    let other_service = credential_key("beta", &["tools.call", "tools.read"], Some("alice"));
    let other_profile = credential_key("alpha", &["tools.call", "tools.read"], Some("bob"));
    let other_resource = AuthCredentialKey::new(
        instance_id("alpha"),
        Some("https://other.example/resource".to_string()),
        Some("https://api.example".to_string()),
        "client-1",
        ["tools.call".to_string(), "tools.read".to_string()],
        Some("alice".to_string()),
    );
    let other_client = AuthCredentialKey::new(
        instance_id("alpha"),
        Some("https://mcp.example/resource".to_string()),
        Some("https://api.example".to_string()),
        "client-2",
        ["tools.call".to_string(), "tools.read".to_string()],
        Some("alice".to_string()),
    );

    assert_eq!(base.storage_id(), reordered.storage_id());
    assert_eq!(base.scope_hash(), reordered.scope_hash());
    for distinct in [
        other_scope,
        other_service,
        other_profile,
        other_resource,
        other_client,
    ] {
        assert_ne!(base.storage_id(), distinct.storage_id());
    }
}

#[tokio::test]
async fn credentials_survive_store_recreation_without_cross_scope_leakage() {
    let keyring = test_keyring();
    let full_scope = credential_key("alpha", &["tools.read", "tools.call"], Some("alice"));
    let read_only = credential_key("alpha", &["tools.read"], Some("alice"));

    let first = KeyringCredentialStore::with_keyring(&full_scope, keyring.clone());
    first.save(stored_credentials()).await.unwrap();
    drop(first);

    let reopened = KeyringCredentialStore::with_keyring(&full_scope, keyring.clone());
    let loaded = reopened.load().await.unwrap().unwrap();
    let loaded_json = serde_json::to_value(loaded).unwrap().to_string();
    assert!(loaded_json.contains("access-secret-value"));
    assert!(loaded_json.contains("refresh-secret-value"));

    let isolated = KeyringCredentialStore::with_keyring(&read_only, keyring);
    assert!(isolated.load().await.unwrap().is_none());
}

#[tokio::test]
async fn client_secret_is_persistent_isolated_and_redacted_from_debug() {
    let keyring = test_keyring();
    let alice = credential_key("alpha", &["tools.call"], Some("alice"));
    let bob = credential_key("alpha", &["tools.call"], Some("bob"));
    let store = KeyringClientSecretStore::with_keyring(&alice, keyring.clone());
    let secret = ClientSecret::new("client-secret-value");

    store.save(&secret).await.unwrap();
    let reopened = KeyringClientSecretStore::with_keyring(&alice, keyring.clone());
    assert_eq!(
        reopened.load().await.unwrap().unwrap().expose(),
        "client-secret-value"
    );
    assert_eq!(format!("{secret:?}"), "ClientSecret([REDACTED])");
    assert!(!format!("{reopened:?}").contains("client-secret-value"));
    assert!(!AuthError::InvalidStoredData
        .to_string()
        .contains("client-secret-value"));

    let isolated = KeyringClientSecretStore::with_keyring(&bob, keyring);
    assert!(isolated.load().await.unwrap().is_none());
}

#[tokio::test]
async fn authorization_state_is_separate_persistent_and_expirable() {
    let keyring = test_keyring();
    let key = credential_key("alpha", &["tools.call"], Some("alice"));
    let credentials = KeyringCredentialStore::with_keyring(&key, keyring.clone());
    credentials.save(stored_credentials()).await.unwrap();

    let state_store =
        KeyringStateStore::with_keyring_and_ttl(&key, keyring.clone(), Duration::from_secs(600));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    state_store
        .save("current-csrf", authorization_state(now))
        .await
        .unwrap();
    assert!(state_store.load("current-csrf").await.unwrap().is_some());
    drop(state_store);

    let reopened =
        KeyringStateStore::with_keyring_and_ttl(&key, keyring.clone(), Duration::from_secs(600));
    assert!(reopened.load("current-csrf").await.unwrap().is_some());
    reopened
        .save("expired-csrf", authorization_state(now.saturating_sub(601)))
        .await
        .unwrap();
    assert!(reopened.load("expired-csrf").await.unwrap().is_none());
    assert_eq!(reopened.purge_expired().await.unwrap(), 0);

    assert!(credentials.load().await.unwrap().is_some());
    reopened.delete("current-csrf").await.unwrap();
    assert!(reopened.load("current-csrf").await.unwrap().is_none());
    assert!(credentials.load().await.unwrap().is_some());
}

fn authorization_code_config() -> AuthConfig {
    serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_id": "client-1",
        "redirect_uri": "http://127.0.0.1:8787/oauth/callback",
        "scopes": ["tools.read"]
    }))
    .unwrap()
}

fn client_credentials_config() -> AuthConfig {
    serde_json::from_value(serde_json::json!({
        "type": "oauth_client_credentials",
        "client_id": "machine-client",
        "scopes": ["tools.call"],
        "client_auth_method": "client_secret_post"
    }))
    .unwrap()
}

#[test]
fn client_credentials_jwt_algorithm_is_typed_and_defaults_to_rs256() {
    let default_config = client_credentials_config();
    let AuthConfig::OAuthClientCredentials(default_config) = default_config else {
        panic!("expected client credentials config");
    };
    assert_eq!(
        default_config.jwt_signing_algorithm,
        JwtSigningAlgorithm::Rs256
    );

    for algorithm in ["rs256", "rs384", "rs512", "es256", "es384"] {
        let config: AuthConfig = serde_json::from_value(serde_json::json!({
            "type": "oauth_client_credentials",
            "client_id": "machine-client",
            "client_auth_method": "private_key_jwt",
            "jwt_signing_algorithm": algorithm
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(config).unwrap()["jwt_signing_algorithm"],
            algorithm
        );
    }

    assert!(serde_json::from_value::<AuthConfig>(serde_json::json!({
        "type": "oauth_client_credentials",
        "client_id": "machine-client",
        "client_auth_method": "private_key_jwt",
        "jwt_signing_algorithm": "hs256"
    }))
    .is_err());
}

#[tokio::test]
async fn private_key_is_persistent_isolated_and_redacted_from_debug() {
    let keyring = test_keyring();
    let alice = credential_key("alpha", &["tools.call"], Some("alice"));
    let bob = credential_key("alpha", &["tools.call"], Some("bob"));
    let store = KeyringPrivateKeyStore::with_keyring(&alice, keyring.clone());
    let private_key = PrivateKey::new(b"private-key-value".to_vec());

    store.save(&private_key).await.unwrap();
    let reopened = KeyringPrivateKeyStore::with_keyring(&alice, keyring.clone());
    assert_eq!(
        reopened.load().await.unwrap().unwrap().expose(),
        b"private-key-value"
    );
    assert_eq!(format!("{private_key:?}"), "PrivateKey([REDACTED])");
    assert!(!format!("{reopened:?}").contains("private-key-value"));

    let isolated = KeyringPrivateKeyStore::with_keyring(&bob, keyring);
    assert!(isolated.load().await.unwrap().is_none());
}

#[tokio::test]
async fn insufficient_scope_status_preserves_required_scope_until_lifecycle_changes() {
    let instance_id = instance_id("scope-upgrade");
    let state_manager = test_state_manager();
    state_manager
        .create(ServiceState::new(
            instance_id,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    let coordinator = AuthCoordinator::for_tests(test_keyring(), state_manager.clone()).unwrap();
    let auth = authorization_code_config();

    coordinator
        .mark_scope_upgrade_required(instance_id, Some("resources.read tools.call"))
        .await;
    assert_eq!(
        coordinator.status_view(instance_id, &auth).await,
        AuthStatusView {
            instance_id,
            status: AuthStatus::ScopeUpgradeRequired,
            flow: Some(AuthFlow::AuthorizationCode),
            scopes: vec!["tools.read".to_string()],
            required_scope: Some("resources.read tools.call".to_string()),
            last_identity_rejected: false,
            client_secret_stored: None,
            private_key_stored: None,
            trace: Vec::new(),
        }
    );

    coordinator
        .set_status(instance_id, AuthStatus::Authenticated)
        .await;
    assert_eq!(coordinator.required_scope(instance_id).await, None);
}

#[tokio::test]
async fn insufficient_scope_without_scope_still_requires_reauthorization() {
    let instance_id = instance_id("scope-upgrade-without-hint");
    let state_manager = test_state_manager();
    state_manager
        .create(ServiceState::new(
            instance_id,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    let coordinator = AuthCoordinator::for_tests(test_keyring(), state_manager.clone()).unwrap();

    coordinator
        .mark_scope_upgrade_required(instance_id, None)
        .await;

    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::ScopeUpgradeRequired
    );
    assert_eq!(coordinator.required_scope(instance_id).await, None);
}

#[tokio::test]
async fn authorization_code_without_credentials_returns_structured_auth_required() {
    let instance_id = instance_id("protected");
    let state_manager = test_state_manager();
    state_manager
        .create(ServiceState::new(
            instance_id,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    let coordinator = AuthCoordinator::for_tests(test_keyring(), state_manager.clone()).unwrap();
    let auth = authorization_code_config();

    let error = match coordinator
        .prepare_http_authorization(instance_id, "http://127.0.0.1:9/mcp", &auth)
        .await
    {
        Ok(_) => panic!("authorization unexpectedly succeeded"),
        Err(error) => error,
    };
    let AuthError::Required(required) = error else {
        panic!("expected structured auth required");
    };
    assert_eq!(required.instance_id, instance_id);
    assert_eq!(required.flow, AuthFlow::AuthorizationCode);
    assert_eq!(required.scopes, vec!["tools.read"]);
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Unauthenticated
    );
}

#[tokio::test]
async fn keyring_credentials_report_presence_per_grant_and_clear_individually() {
    let instance_id = instance_id("keyring-presence");
    let coordinator = AuthCoordinator::for_tests(test_keyring(), test_state_manager()).unwrap();
    let base_url = "https://mcp.example/mcp";
    let auth = authorization_code_config();
    let scoped: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_id": "client-1",
        "redirect_uri": "http://127.0.0.1:8787/oauth/callback",
        "scopes": ["tools.read", "tools.call"]
    }))
    .unwrap();
    let dynamic: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_registration": "dynamic"
    }))
    .unwrap();
    let absent = KeyringCredentials {
        client_secret: Some(false),
        private_key: Some(false),
    };
    async fn stored(
        coordinator: &AuthCoordinator,
        instance_id: crate::identity::InstanceId,
        auth: &AuthConfig,
    ) -> KeyringCredentials {
        coordinator
            .stored_keyring_credentials(instance_id, "https://mcp.example/mcp", auth)
            .await
    }

    // Grants without an explicit identity slot can hold no key material.
    assert_eq!(
        stored(&coordinator, instance_id, &AuthConfig::None).await,
        KeyringCredentials::ABSENT
    );
    assert_eq!(
        stored(&coordinator, instance_id, &dynamic).await,
        KeyringCredentials::ABSENT
    );
    assert_eq!(stored(&coordinator, instance_id, &auth).await, absent);

    coordinator
        .save_client_secret(instance_id, base_url, &auth, ClientSecret::new("s3cret"))
        .await
        .unwrap();
    coordinator
        .save_private_key(
            instance_id,
            base_url,
            &auth,
            PrivateKey::new(b"KEY".to_vec()),
        )
        .await
        .unwrap();
    assert_eq!(
        stored(&coordinator, instance_id, &auth).await,
        KeyringCredentials {
            client_secret: Some(true),
            private_key: Some(true)
        }
    );

    // The slot is grant-exact: another scope set never sees this material.
    assert_eq!(stored(&coordinator, instance_id, &scoped).await, absent);

    coordinator
        .clear_client_secret(instance_id, base_url, &auth)
        .await
        .unwrap();
    assert_eq!(
        stored(&coordinator, instance_id, &auth).await,
        KeyringCredentials {
            client_secret: Some(false),
            private_key: Some(true)
        }
    );
    coordinator
        .clear_private_key(instance_id, base_url, &auth)
        .await
        .unwrap();
    assert_eq!(stored(&coordinator, instance_id, &auth).await, absent);
    // Removing an absent key is not an error.
    coordinator
        .clear_private_key(instance_id, base_url, &auth)
        .await
        .unwrap();
}

#[tokio::test]
async fn unreadable_keyring_leaves_credential_presence_unknown() {
    let instance_id = instance_id("keyring-closed");
    let coordinator = AuthCoordinator::for_tests(closed_keyring(), test_state_manager()).unwrap();

    assert_eq!(
        coordinator
            .stored_keyring_credentials(
                instance_id,
                "https://mcp.example/mcp",
                &authorization_code_config()
            )
            .await,
        KeyringCredentials {
            client_secret: None,
            private_key: None
        }
    );
}

#[tokio::test]
async fn omitted_resource_uses_service_url_for_secure_credential_isolation() {
    let keyring = test_keyring();
    let instance_id = instance_id("machine");
    let state_manager = test_state_manager();
    state_manager
        .create(ServiceState::new(
            instance_id,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    let coordinator = AuthCoordinator::for_tests(keyring.clone(), state_manager.clone()).unwrap();
    let auth = client_credentials_config();
    let base_url = "https://mcp.example/mcp";

    coordinator
        .save_client_secret(
            instance_id,
            base_url,
            &auth,
            ClientSecret::new("machine-secret"),
        )
        .await
        .unwrap();

    let expected_key = AuthCredentialKey::new(
        instance_id,
        Some(base_url.to_string()),
        None,
        "machine-client",
        ["tools.call".to_string()],
        None,
    );
    let different_resource_key = AuthCredentialKey::new(
        instance_id,
        Some("https://other.example/mcp".to_string()),
        None,
        "machine-client",
        ["tools.call".to_string()],
        None,
    );

    assert_eq!(
        KeyringClientSecretStore::with_keyring(&expected_key, keyring.clone())
            .load()
            .await
            .unwrap()
            .unwrap()
            .expose(),
        "machine-secret"
    );
    assert!(
        KeyringClientSecretStore::with_keyring(&different_resource_key, keyring)
            .load()
            .await
            .unwrap()
            .is_none()
    );
}

#[derive(Default)]
struct CimdOAuthClient {
    requests: Mutex<Vec<String>>,
    supports_cimd: bool,
}

impl rmcp::transport::auth::OAuthHttpClient for CimdOAuthClient {
    fn execute(
        &self,
        request: rmcp::transport::auth::OAuthHttpRequest,
    ) -> rmcp::transport::auth::OAuthHttpClientFuture<'_> {
        let uri = request.request.uri().to_string();
        self.requests.lock().unwrap().push(uri.clone());
        let response = if uri == "https://mcp.example/mcp" {
            http::Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(
                    http::header::WWW_AUTHENTICATE,
                    r#"Bearer resource_metadata="https://mcp.example/.well-known/oauth-protected-resource""#,
                )
                .body(Vec::new())
                .unwrap()
        } else if uri == "https://mcp.example/.well-known/oauth-protected-resource" {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "resource": "https://mcp.example/mcp",
                        "authorization_servers": ["https://issuer.example"]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else if uri == "https://issuer.example/.well-known/oauth-authorization-server" {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "issuer": "https://issuer.example",
                        "authorization_endpoint": "https://issuer.example/authorize",
                        "token_endpoint": "https://issuer.example/token",
                        "registration_endpoint": "https://issuer.example/register",
                        "response_types_supported": ["code"],
                        "code_challenge_methods_supported": ["S256"],
                        "client_id_metadata_document_supported": self.supports_cimd
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else {
            http::Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Vec::new())
                .unwrap()
        };
        Box::pin(async move { Ok(response) })
    }
}

#[tokio::test]
async fn authorization_code_uses_client_metadata_url_as_client_id() {
    let oauth_client = Arc::new(CimdOAuthClient {
        supports_cimd: true,
        ..Default::default()
    });
    let instance_id = instance_id("cimd");
    let state_manager = test_state_manager();
    state_manager
        .create(ServiceState::new(
            instance_id,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();
    let auth: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_metadata_url": "https://client.example/mcpstore.json"
    }))
    .unwrap();

    let start = coordinator
        .begin_authorization(instance_id, "https://mcp.example/mcp", &auth)
        .await
        .unwrap();
    let query = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>();
    assert_eq!(
        query.get("client_id").map(String::as_str),
        Some("https://client.example/mcpstore.json")
    );
    assert!(oauth_client
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|uri| !uri.ends_with("/register")));
}

#[tokio::test]
async fn authorization_code_never_falls_back_to_dynamic_registration() {
    let oauth_client = Arc::new(CimdOAuthClient::default());
    let instance_id = instance_id("cimd-only");
    let state_manager = test_state_manager();
    state_manager
        .create(ServiceState::new(
            instance_id,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();
    let auth: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_metadata_url": "https://client.example/mcpstore.json"
    }))
    .unwrap();

    let error = coordinator
        .begin_authorization(instance_id, "https://mcp.example/mcp", &auth)
        .await
        .unwrap_err();
    assert!(matches!(error, AuthError::InvalidConfig(_)));
    assert!(oauth_client
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|uri| !uri.ends_with("/register")));
}

/// Mock of an MCP endpoint plus an OAuth authorization server that supports
/// Dynamic Client Registration. All requests are answered in-memory; nothing
/// touches the network.
#[derive(Default)]
struct DynamicRegOAuthClient {
    requests: Mutex<Vec<String>>,
    register_bodies: Mutex<Vec<HashMap<String, serde_json::Value>>>,
    token_forms: Mutex<Vec<HashMap<String, String>>>,
    /// `Some(url)` is advertised in the authorization server metadata and the
    /// mock serves the registration response at that URL; `None` means no
    /// registration_endpoint is advertised.
    registration_endpoint: Option<String>,
    /// When false every discovery document 404s so discovery falls back to
    /// synthesized legacy endpoints.
    publish_discovery: bool,
    /// Authorization server issuer override; empty means the default
    /// `https://issuer.example` so existing fixtures need no setup.
    issuer: Mutex<String>,
    /// Token lifetime advertised by the token endpoint; `None` means 3600s.
    expires_in: Mutex<Option<u64>>,
    /// `Some((status, error))` makes the token endpoint answer every
    /// refresh-token grant with that OAuth error instead of a token.
    refresh_grant_failure: Mutex<Option<(u16, &'static str)>>,
}

const DEFAULT_MOCK_ISSUER: &str = "https://issuer.example";
const MOCK_BASE_URL: &str = "https://mcp.example/mcp";

impl DynamicRegOAuthClient {
    fn register_call_count(&self) -> usize {
        self.register_bodies.lock().unwrap().len()
    }

    fn issuer_base(&self) -> String {
        let issuer = self.issuer.lock().unwrap();
        if issuer.is_empty() {
            DEFAULT_MOCK_ISSUER.to_string()
        } else {
            issuer.clone()
        }
    }

    fn set_issuer(&self, issuer: &str) {
        *self.issuer.lock().unwrap() = issuer.to_string();
    }

    fn set_expires_in(&self, seconds: u64) {
        *self.expires_in.lock().unwrap() = Some(seconds);
    }

    fn fail_refresh_grants(&self, status: u16, error: &'static str) {
        *self.refresh_grant_failure.lock().unwrap() = Some((status, error));
    }

    fn authorization_server_metadata(&self) -> serde_json::Value {
        let issuer = self.issuer_base();
        let mut metadata = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"]
        });
        if let Some(endpoint) = self.registration_endpoint.as_deref() {
            metadata["registration_endpoint"] = serde_json::Value::String(endpoint.to_string());
        }
        metadata
    }
}

impl rmcp::transport::auth::OAuthHttpClient for DynamicRegOAuthClient {
    fn execute(
        &self,
        request: rmcp::transport::auth::OAuthHttpRequest,
    ) -> rmcp::transport::auth::OAuthHttpClientFuture<'_> {
        let uri = request.request.uri().to_string();
        let method = request.request.method().clone();
        let issuer = self.issuer_base();
        self.requests.lock().unwrap().push(uri.clone());

        let registration_endpoint = self.registration_endpoint.clone();
        let publish_discovery = self.publish_discovery;
        let register_body = request.request.body().clone();
        let response = if uri == "https://mcp.example/mcp" {
            http::Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(
                    http::header::WWW_AUTHENTICATE,
                    r#"Bearer resource_metadata="https://mcp.example/.well-known/oauth-protected-resource""#,
                )
                .body(Vec::new())
                .unwrap()
        } else if publish_discovery
            && uri == "https://mcp.example/.well-known/oauth-protected-resource"
        {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "resource": "https://mcp.example/mcp",
                        "authorization_servers": [issuer]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else if publish_discovery
            && uri == format!("{issuer}/.well-known/oauth-authorization-server")
        {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(&self.authorization_server_metadata()).unwrap())
                .unwrap()
        } else if method == http::Method::POST
            && registration_endpoint.as_deref() == Some(uri.as_str())
        {
            let body: HashMap<String, serde_json::Value> =
                serde_json::from_slice(&register_body).unwrap_or_default();
            self.register_bodies.lock().unwrap().push(body);
            http::Response::builder()
                .status(StatusCode::CREATED)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "client_id": "dyn-client-123",
                        "client_name": "mcpstore",
                        "redirect_uris": ["http://127.0.0.1:8787/oauth/callback"],
                        "grant_types": ["authorization_code", "refresh_token"],
                        "token_endpoint_auth_method": "none",
                        "response_types": ["code"]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else if method == http::Method::POST && uri == format!("{issuer}/token") {
            let request_url = reqwest::Url::parse(&format!(
                "https://fixture.invalid/?{}",
                String::from_utf8_lossy(request.request.body())
            ))
            .unwrap();
            let form = request_url
                .query_pairs()
                .into_owned()
                .collect::<HashMap<_, _>>();
            self.token_forms.lock().unwrap().push(form.clone());
            let refresh_failure = (form.get("grant_type").map(String::as_str)
                == Some("refresh_token"))
            .then(|| *self.refresh_grant_failure.lock().unwrap())
            .flatten();
            let response = match refresh_failure {
                Some((status, error)) => http::Response::builder()
                    .status(status)
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .body(serde_json::to_vec(&serde_json::json!({ "error": error })).unwrap())
                    .unwrap(),
                None => http::Response::builder()
                    .status(StatusCode::OK)
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .body(
                        serde_json::to_vec(&serde_json::json!({
                            "access_token": "dyn-access-token",
                            "token_type": "Bearer",
                            "expires_in": self.expires_in.lock().unwrap().unwrap_or(3600),
                            "refresh_token": "dyn-refresh-token",
                            "scope": "tools.read"
                        }))
                        .unwrap(),
                    )
                    .unwrap(),
            };
            response
        } else {
            http::Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Vec::new())
                .unwrap()
        };
        Box::pin(async move { Ok(response) })
    }
}

/// Credential slots are isolated per issuer: after a full login against one
/// authorization server, the same instance + config pointed at a different
/// issuer must not resolve the previous issuer's credentials.
#[tokio::test]
async fn dynamic_registration_credentials_are_isolated_per_issuer() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        registration_endpoint: Some("https://issuer.example/register".to_string()),
        publish_discovery: true,
        ..Default::default()
    });
    let keyring = test_keyring();
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "dynamic-issuer-split").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        keyring,
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();
    let auth = dynamic_auth_config();
    let base_url = "https://mcp.example/mcp";

    // Full login at issuer A.
    let start = coordinator
        .begin_authorization(instance_id, base_url, &auth)
        .await
        .unwrap();
    let state = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>()
        .remove("state")
        .expect("csrf state in URL");
    coordinator
        .complete_authorization_callback(instance_id, "the-code", &state, None)
        .await
        .unwrap();
    assert_eq!(oauth_client.register_call_count(), 1);

    // The stored slot resolves the issuer-A credentials.
    let manager = coordinator
        .prepare_http_authorization(instance_id, base_url, &auth)
        .await
        .expect("issuer-A slot must resolve after login");
    assert!(manager.get_access_token().await.is_ok());

    // Same instance, same config, different issuer: a different slot. The
    // issuer-A credentials must not leak into it.
    oauth_client.set_issuer("https://issuer2.example");
    let error = match coordinator
        .prepare_http_authorization(instance_id, base_url, &auth)
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("issuer-B slot must not resolve issuer-A credentials"),
    };
    assert!(
        matches!(error, AuthError::Required(_)),
        "expected Required, got: {error:?}"
    );
    // No registration happened on the connect path (it never registers), and
    // a fresh login at the new issuer registers separately.
    assert_eq!(oauth_client.register_call_count(), 1);
    let start = coordinator
        .begin_authorization(instance_id, base_url, &auth)
        .await
        .unwrap();
    let query = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>();
    assert_eq!(
        query.get("client_id").map(String::as_str),
        Some("dyn-client-123")
    );
    assert_eq!(oauth_client.register_call_count(), 2);
}

/// rmcp stopped sending `scope` on refresh-token requests in 3.11 (RFC 6749 §6
/// makes it optional). Providers that require the parameter reject such a
/// refresh, so a manager restored from stored credentials must keep sending the
/// granted scopes — on the explicit refresh path and on the connect path, which
/// refreshes an expired token internally.
#[tokio::test]
async fn token_refresh_keeps_sending_the_granted_scopes() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        registration_endpoint: Some("https://issuer.example/register".to_string()),
        publish_discovery: true,
        ..Default::default()
    });
    let keyring = test_keyring();
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "refresh-scope").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        keyring,
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();
    let auth = dynamic_auth_config();
    let base_url = "https://mcp.example/mcp";

    let start = coordinator
        .begin_authorization(instance_id, base_url, &auth)
        .await
        .unwrap();
    let state = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>()
        .remove("state")
        .expect("csrf state in URL");
    coordinator
        .complete_authorization_callback(instance_id, "the-code", &state, None)
        .await
        .unwrap();

    let last_refresh_form = || {
        oauth_client
            .token_forms
            .lock()
            .unwrap()
            .iter()
            .filter(|form| form.get("grant_type").map(String::as_str) == Some("refresh_token"))
            .next_back()
            .cloned()
            .expect("a refresh-token request was recorded")
    };

    // Explicit refresh.
    coordinator
        .refresh(instance_id, base_url, &auth)
        .await
        .unwrap();
    assert_eq!(
        last_refresh_form().get("scope").map(String::as_str),
        Some("tools.read")
    );

    // Connect path: the next refresh stores an already-expired token, so
    // obtaining an access token has to refresh it again.
    oauth_client.set_expires_in(0);
    coordinator
        .refresh(instance_id, base_url, &auth)
        .await
        .unwrap();
    let manager = coordinator
        .prepare_http_authorization(instance_id, base_url, &auth)
        .await
        .unwrap();
    assert!(manager.get_access_token().await.is_ok());
    assert_eq!(
        last_refresh_form().get("scope").map(String::as_str),
        Some("tools.read")
    );
}

/// Completes the dynamic-registration login of `instance` against the mock
/// authorization server.
async fn dynamic_login(coordinator: &AuthCoordinator, instance_id: crate::identity::InstanceId) {
    let start = coordinator
        .begin_authorization(instance_id, MOCK_BASE_URL, &dynamic_auth_config())
        .await
        .unwrap();
    let state = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>()
        .remove("state")
        .expect("csrf state in URL");
    coordinator
        .complete_authorization_callback(instance_id, "the-code", &state, None)
        .await
        .unwrap();
}

async fn identity_rejected(
    coordinator: &AuthCoordinator,
    instance_id: crate::identity::InstanceId,
    auth: &AuthConfig,
) -> bool {
    coordinator
        .status_view(instance_id, auth)
        .await
        .last_identity_rejected
}

/// A logged-in client, as `connect` builds it for a stored grant.
async fn logged_in_client(
    coordinator: &AuthCoordinator,
    instance_id: crate::identity::InstanceId,
) -> McpStoreOAuthClient {
    dynamic_login(coordinator, instance_id).await;
    let auth = dynamic_auth_config();
    let manager = coordinator
        .prepare_http_authorization(instance_id, MOCK_BASE_URL, &auth)
        .await
        .unwrap();
    McpStoreOAuthClient::new(
        ObservedHttpClient::new(reqwest::Client::new(), instance_id),
        manager,
        coordinator.clone(),
        instance_id,
        MOCK_BASE_URL,
        auth,
    )
}

async fn post_ping(
    client: &McpStoreOAuthClient,
    endpoint: Arc<str>,
) -> Result<StreamableHttpPostResponse, StreamableHttpError<reqwest::Error>> {
    let ping: ClientJsonRpcMessage = serde_json::from_value(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "ping", "params": null
    }))
    .unwrap();
    client
        .post_message(endpoint, ping, None, None, HashMap::new())
        .await
}

/// `last_identity_rejected` tells the user a completed login was refused for
/// good. Every failed refresh drops the stored grant, but only the
/// authorization server's definitive `invalid_grant` is a refusal: a login
/// that never happened or a provider outage must leave the flag alone.
#[tokio::test]
async fn identity_rejection_is_recorded_only_for_a_rejected_refresh_token() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        registration_endpoint: Some("https://issuer.example/register".to_string()),
        publish_discovery: true,
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "identity-rejected").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();
    let auth = dynamic_auth_config();
    let refresh_failed = |result: Result<(), AuthError>| match result {
        Err(AuthError::RefreshFailed) => {}
        other => panic!("expected RefreshFailed, got {other:?}"),
    };

    // No login ever completed: nothing was rejected.
    refresh_failed(coordinator.refresh(instance_id, MOCK_BASE_URL, &auth).await);
    assert!(!identity_rejected(&coordinator, instance_id, &auth).await);

    // The provider is unavailable: the grant is dropped, not rejected.
    oauth_client.fail_refresh_grants(503, "temporarily_unavailable");
    dynamic_login(&coordinator, instance_id).await;
    refresh_failed(coordinator.refresh(instance_id, MOCK_BASE_URL, &auth).await);
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Unauthenticated
    );
    assert!(!identity_rejected(&coordinator, instance_id, &auth).await);

    // `invalid_grant` (a revoked or expired refresh token) is definitive.
    oauth_client.fail_refresh_grants(400, "invalid_grant");
    dynamic_login(&coordinator, instance_id).await;
    refresh_failed(coordinator.refresh(instance_id, MOCK_BASE_URL, &auth).await);
    assert!(identity_rejected(&coordinator, instance_id, &auth).await);
    let view = coordinator.status_view(instance_id, &auth).await;
    assert_eq!(view.status, AuthStatus::Unauthenticated);
    assert!(
        view.trace.iter().any(|step| {
            (
                step.operation.as_str(),
                step.step.as_str(),
                step.outcome.as_str(),
                step.detail.as_deref(),
            ) == ("refresh", "token", "error", Some("invalid_grant"))
        }),
        "the trace must name the definitive rejection: {:?}",
        view.trace
    );
    assert!(
        matches!(
            coordinator
                .prepare_http_authorization(instance_id, MOCK_BASE_URL, &auth)
                .await,
            Err(AuthError::Required(_))
        ),
        "the rejected grant must not survive"
    );

    // Starting a login clears the flag; dropping statuses drops it with them.
    async fn login_then_rejected_refresh(
        coordinator: &AuthCoordinator,
        instance_id: crate::identity::InstanceId,
        auth: &AuthConfig,
    ) {
        dynamic_login(coordinator, instance_id).await;
        assert!(!identity_rejected(coordinator, instance_id, auth).await);
        assert!(coordinator
            .refresh(instance_id, MOCK_BASE_URL, auth)
            .await
            .is_err());
        assert!(identity_rejected(coordinator, instance_id, auth).await);
    }
    login_then_rejected_refresh(&coordinator, instance_id, &auth).await;
    coordinator.remove_status(instance_id).await;
    assert!(!identity_rejected(&coordinator, instance_id, &auth).await);
    login_then_rejected_refresh(&coordinator, instance_id, &auth).await;
    coordinator
        .retain_statuses(&std::collections::HashSet::new())
        .await;
    assert!(!identity_rejected(&coordinator, instance_id, &auth).await);
    login_then_rejected_refresh(&coordinator, instance_id, &auth).await;
    coordinator.clear_statuses().await;
    assert!(!identity_rejected(&coordinator, instance_id, &auth).await);
}

/// The resource-server side of the same promise, through the real request
/// path. The server below refuses every request, as one does when it will not
/// accept this client's identity at all.
#[tokio::test]
async fn server_refusing_a_fresh_token_marks_the_identity_rejected() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Arc::from(format!("http://{}/mcp", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0_u8; 2048];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let _ = tokio::io::AsyncWriteExt::write_all(
                &mut socket,
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer error=\"invalid_token\", resource_metadata=\"https://mcp.example/.well-known/oauth-protected-resource\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        }
    });
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        registration_endpoint: Some("https://issuer.example/register".to_string()),
        publish_discovery: true,
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "identity-rejected-on-request").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();
    let auth = dynamic_auth_config();

    // A valid token, refreshed on demand, is still refused.
    let client = logged_in_client(&coordinator, instance_id).await;
    let error = post_ping(&client, Arc::clone(&endpoint)).await.unwrap_err();
    assert!(
        matches!(error, StreamableHttpError::AuthRequired(_)),
        "expected the server's challenge, got {error:?}"
    );
    assert!(identity_rejected(&coordinator, instance_id, &auth).await);
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Unauthenticated
    );

    // The provider is unavailable when an expired token needs a refresh: a
    // failed refresh, not a refusal.
    oauth_client.set_expires_in(0);
    let client = logged_in_client(&coordinator, instance_id).await;
    oauth_client.fail_refresh_grants(503, "temporarily_unavailable");
    let error = post_ping(&client, Arc::clone(&endpoint)).await.unwrap_err();
    assert!(
        matches!(
            error,
            StreamableHttpError::Auth(RmcpAuthError::TokenRefreshFailed(_))
        ),
        "expected the transient refresh failure, got {error:?}"
    );
    assert!(!identity_rejected(&coordinator, instance_id, &auth).await);
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Unauthenticated
    );

    // Refused, and the authorization server rejects the refresh token.
    oauth_client.set_expires_in(3600);
    oauth_client.fail_refresh_grants(400, "invalid_grant");
    let client = logged_in_client(&coordinator, instance_id).await;
    let error = post_ping(&client, Arc::clone(&endpoint)).await.unwrap_err();
    assert!(
        matches!(error, StreamableHttpError::AuthRequired(_)),
        "expected the server's challenge, got {error:?}"
    );
    assert!(identity_rejected(&coordinator, instance_id, &auth).await);

    server.abort();
}

/// Discovery fixture that publishes OAuth metadata ONLY behind the
/// resource_metadata pointer advertised in a challenge; every well-known URL
/// derived from the base URL 404s. A dynamic login that succeeds against this
/// fixture must have followed the challenge pointer.
#[derive(Default)]
struct PointerDiscoveryClient {
    requests: Mutex<Vec<String>>,
}

impl rmcp::transport::auth::OAuthHttpClient for PointerDiscoveryClient {
    fn execute(
        &self,
        request: rmcp::transport::auth::OAuthHttpRequest,
    ) -> rmcp::transport::auth::OAuthHttpClientFuture<'_> {
        let uri = request.request.uri().to_string();
        let method = request.request.method().clone();
        self.requests.lock().unwrap().push(uri.clone());
        let response = if uri == "https://pointer.example/.well-known/oauth-protected-resource" {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "resource": "https://mcp.example/mcp",
                        "authorization_servers": ["https://issuer.example"]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else if uri == "https://issuer.example/.well-known/oauth-authorization-server" {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "issuer": "https://issuer.example",
                        "authorization_endpoint": "https://issuer.example/authorize",
                        "token_endpoint": "https://issuer.example/token",
                        "registration_endpoint": "https://issuer.example/register",
                        "response_types_supported": ["code"],
                        "code_challenge_methods_supported": ["S256"]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else if method == http::Method::POST && uri == "https://issuer.example/register" {
            http::Response::builder()
                .status(StatusCode::CREATED)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "client_id": "dyn-client-123",
                        "client_name": "mcpstore",
                        "redirect_uris": ["http://127.0.0.1:8787/oauth/callback"],
                        "grant_types": ["authorization_code", "refresh_token"],
                        "token_endpoint_auth_method": "none",
                        "response_types": ["code"]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else {
            http::Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Vec::new())
                .unwrap()
        };
        Box::pin(async move { Ok(response) })
    }
}

/// A remembered challenge must not leak across instances or resources: the
/// hint only applies to the exact (instance, resource) pair it was issued
/// for, non-Bearer challenges are ignored, and dropping the instance drops
/// the hint.
#[tokio::test]
async fn remembered_challenges_are_bearer_only_and_bound_to_instance_and_resource() {
    let coordinator = AuthCoordinator::for_tests(test_keyring(), test_state_manager()).unwrap();
    let instance = instance_id("challenge-binding");
    let challenge =
        r#"Bearer resource_metadata="https://mcp.example/.well-known/oauth-protected-resource""#;

    coordinator
        .remember_challenge(instance, "https://mcp.example/mcp", "Basic realm=\"mcp\"")
        .await;
    assert_eq!(
        coordinator
            .remembered_challenge(instance, "https://mcp.example/mcp")
            .await,
        None,
        "non-Bearer challenges are not OAuth hints"
    );

    coordinator
        .remember_challenge(instance, "https://mcp.example/mcp", challenge)
        .await;
    assert_eq!(
        coordinator
            .remembered_challenge(instance, "https://mcp.example/mcp")
            .await
            .as_deref(),
        Some(challenge)
    );
    assert_eq!(
        coordinator
            .remembered_challenge(instance, "https://other.example/mcp")
            .await,
        None,
        "a challenge must not be reused for a different resource"
    );
    assert_eq!(
        coordinator
            .remembered_challenge(instance_id("challenge-other"), "https://mcp.example/mcp")
            .await,
        None,
        "a challenge must not be reused for a different instance"
    );

    coordinator.remove_status(instance).await;
    assert_eq!(
        coordinator
            .remembered_challenge(instance, "https://mcp.example/mcp")
            .await,
        None,
        "removing the instance drops its challenge"
    );
}

/// Metadata discovery must prefer the resource_metadata pointer of the
/// challenge a real handshake received over well-known guessing — and on a
/// fresh coordinator (no challenge cached, e.g. after a daemon restart) it
/// must still behave sanely without one.
#[tokio::test]
async fn remembered_bearer_challenge_routes_discovery_to_the_advertised_pointer() {
    let oauth_client = Arc::new(PointerDiscoveryClient::default());
    let state_manager = test_state_manager();
    let instance = seeded_instance(&state_manager, "challenge-pointer").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();
    let base_url = "https://mcp.example/mcp";
    let auth = dynamic_auth_config();

    // No challenge cached (fresh start): the pointer is load-bearing, and the
    // login fails cleanly instead of registering against guessed endpoints.
    let error = coordinator
        .begin_authorization(instance, base_url, &auth)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AuthError::InvalidConfig(_)),
        "expected InvalidConfig without a challenge, got: {error:?}"
    );
    let requests = oauth_client.requests.lock().unwrap().clone();
    assert!(
        requests
            .iter()
            .all(|uri| !uri.starts_with("https://pointer.example/")),
        "well-known guessing must not reach the pointer-only document: {requests:?}"
    );
    assert!(
        requests.iter().all(|uri| !uri.ends_with("/register")),
        "no dynamic registration without usable metadata: {requests:?}"
    );

    // With the handshake's challenge remembered, discovery follows its
    // resource_metadata pointer (which here is the only published document)
    // and dynamic registration runs against the discovered issuer.
    coordinator
        .remember_challenge(
            instance,
            base_url,
            r#"Bearer resource_metadata="https://pointer.example/.well-known/oauth-protected-resource""#,
        )
        .await;
    let requests_before = oauth_client.requests.lock().unwrap().len();
    let start = coordinator
        .begin_authorization(instance, base_url, &auth)
        .await
        .unwrap();
    let query = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>();
    assert_eq!(
        query.get("client_id").map(String::as_str),
        Some("dyn-client-123")
    );
    let requests = oauth_client.requests.lock().unwrap()[requests_before..].to_vec();
    assert!(
        requests
            .iter()
            .any(|uri| uri == "https://pointer.example/.well-known/oauth-protected-resource"),
        "discovery must fetch the challenge's resource_metadata pointer: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .all(|uri| !uri.starts_with("https://mcp.example/.well-known")),
        "the challenge pointer must pre-empt well-known guessing: {requests:?}"
    );
}

async fn seeded_instance(
    state_manager: &Arc<crate::state::ServiceStateManager>,
    name: &str,
) -> crate::identity::InstanceId {
    let instance_id = instance_id(name);
    state_manager
        .create(ServiceState::new(
            instance_id,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    instance_id
}

fn dynamic_auth_config() -> AuthConfig {
    serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_registration": "dynamic"
    }))
    .unwrap()
}

/// Panel button pathway for a URL-only protected service, end to end at the
/// API-contract level: connect fails with `connection_auth_required`, auth
/// status stays `not_required` (the pair the panel branch reads), the login
/// click patches auth into the scope without losing anything, the auth gate
/// passes, and the browser login registers exactly once.
#[tokio::test]
async fn url_only_401_surfaces_the_panel_login_pathway() {
    // Every request is rejected with the Bearer challenge (as on deployed
    // endpoints): auth detection rides the real MCP handshake, there is no
    // separate preflight probe anymore.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0_u8; 2048];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let _ = tokio::io::AsyncWriteExt::write_all(
                &mut socket,
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer resource_metadata=\"https://mcp.example/.well-known/oauth-protected-resource\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        }
    });

    let path = std::env::temp_dir().join(format!(
        "mcpstore-auth-login-pathway-{}.json",
        std::process::id()
    ));
    let store = crate::store::MCPStore::setup(Some(path.to_str().unwrap())).unwrap();
    let config: crate::config::ServerConfig = serde_json::from_value(serde_json::json!({
        "transport": "streamable-http",
        "url": endpoint,
    }))
    .unwrap();
    store.add_service("protected", config).await.unwrap();
    let instance = instance_id("protected");

    // 1. Connect: the auth gate fails with the exact wire failure code the
    //    panel branch keys on.
    let error = store.connect_service(instance).await.unwrap_err();
    assert_eq!(
        error.code(),
        crate::error::FailureCode::ConnectionAuthRequired
    );
    // The handshake's own challenge is remembered for the OAuth login that
    // follows, bound to this instance and endpoint.
    let remembered = store
        .kernel
        .control
        .auth
        .remembered_challenge(instance, &endpoint)
        .await
        .expect("challenge remembered from the failed handshake");
    assert!(
        remembered.starts_with("Bearer"),
        "expected the Bearer challenge, got: {remembered}"
    );

    // 2. Auth status: not_required — unverified services must not read as
    //    signed in or configured.
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        registration_endpoint: Some("https://issuer.example/register".to_string()),
        publish_discovery: true,
        ..Default::default()
    });
    let keyring = test_keyring();
    let state_manager = test_state_manager();
    state_manager
        .create(crate::state::ServiceState::new(
            instance,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        keyring.clone(),
        oauth_client.clone(),
        state_manager.clone(),
    )
    .unwrap();
    assert_eq!(coordinator.status(instance).await, AuthStatus::NotRequired);

    // 3. The login click: auth-only patch keeps the definition intact…
    store
        .patch_service_scope_auth(
            "protected",
            &ScopeRef::Store,
            Some(serde_json::json!({"type": "oauth_authorization_code", "client_registration": "dynamic"})),
            None,
        )
        .await
        .unwrap();
    let descriptor = store
        .get_service_scope_descriptor("protected", &ScopeRef::Store)
        .await
        .unwrap()
        .expect("scope declared by the patch");
    assert_eq!(
        descriptor.config.get("auth"),
        Some(
            &serde_json::json!({"type": "oauth_authorization_code", "client_registration": "dynamic"})
        )
    );

    // 4. …and the auth gate now passes the instance through (the endpoint
    //    itself may still fail later; the OAuth precondition is satisfied).
    store.ensure_http_oauth_config(instance).await.unwrap();

    // 5. The browser login registers exactly once and returns the assigned
    //    client id.
    let start = coordinator
        .begin_authorization(instance, "https://mcp.example/mcp", &dynamic_auth_config())
        .await
        .unwrap();
    assert_eq!(oauth_client.register_call_count(), 1);
    let query = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>();
    assert_eq!(
        query.get("client_id").map(String::as_str),
        Some("dyn-client-123")
    );

    server.abort();
    std::fs::remove_file(path).ok();
}

#[test]
fn dynamic_registration_config_validation() {
    let dynamic: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_registration": "dynamic"
    }))
    .unwrap();
    assert!(dynamic.validate().is_ok());

    // Explicit default omits the field entirely (backward compatible wire form).
    let explicit: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_id": "pre-registered"
    }))
    .unwrap();
    assert!(explicit.validate().is_ok());
    let serialized = serde_json::to_value(&explicit).unwrap();
    assert!(serialized.get("client_registration").is_none());

    // Dynamic registration serializes the marker.
    let serialized = serde_json::to_value(&dynamic).unwrap();
    assert_eq!(
        serialized.get("client_registration"),
        Some(&serde_json::Value::String("dynamic".to_string()))
    );

    // Dynamic registration excludes every explicit client identity.
    for conflicting in [
        serde_json::json!({
            "type": "oauth_authorization_code",
            "client_registration": "dynamic",
            "client_id": "explicit"
        }),
        serde_json::json!({
            "type": "oauth_authorization_code",
            "client_registration": "dynamic",
            "client_metadata_url": "https://client.example/mcpstore.json"
        }),
        serde_json::json!({
            "type": "oauth_authorization_code",
            "client_registration": "dynamic",
            "client_auth_method": "client_secret_basic"
        }),
    ] {
        let error = serde_json::from_value::<AuthConfig>(conflicting)
            .err()
            .map(|error| error.to_string())
            .unwrap_or_else(|| {
                serde_json::from_value::<AuthConfig>(serde_json::json!({
                    "type": "oauth_authorization_code",
                    "client_registration": "dynamic"
                }))
                .unwrap()
                .validate()
                .expect_err("conflicting dynamic config must be rejected")
            });
        assert!(!error.is_empty());
    }

    // The default mode is Automatic: a bare authorization-code config (no
    // identity, no mode) falls through to dynamic registration and is legal.
    let automatic: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code"
    }))
    .unwrap();
    assert!(automatic.validate().is_ok());
    let serialized = serde_json::to_value(&automatic).unwrap();
    assert!(serialized.get("client_registration").is_none());

    // A forced explicit mode with no identity is the only rejected shape.
    let error = serde_json::from_value::<AuthConfig>(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_registration": "explicit"
    }))
    .err()
    .map(|error| error.to_string())
    .unwrap_or_else(|| {
        serde_json::from_value::<AuthConfig>(serde_json::json!({
            "type": "oauth_authorization_code",
            "client_registration": "explicit",
            "redirect_uri": "http://127.0.0.1:8787/oauth/callback"
        }))
        .unwrap()
        .validate()
        .expect_err("empty explicit config must be rejected")
    });
    assert!(error.contains("client_id"));

    // An explicit client_id equal to the dynamic sentinel stays fully legal in
    // both explicit flows: real deserialization must succeed unchanged. Slots
    // stay distinct through issuer namespacing, not by banning the string.
    for explicit_sentinel in [
        serde_json::json!({
            "type": "oauth_authorization_code",
            "client_id": "dynamic",
            "redirect_uri": "http://127.0.0.1:8787/oauth/callback"
        }),
        serde_json::json!({
            "type": "oauth_client_credentials",
            "client_id": "dynamic"
        }),
    ] {
        let deserialized = serde_json::from_value::<AuthConfig>(explicit_sentinel.clone())
            .unwrap_or_else(|error| {
                panic!("explicit client_id \"dynamic\" must deserialize: {error}")
            });
        deserialized.validate().unwrap_or_else(|error| {
            panic!("explicit client_id \"dynamic\" must validate: {error}")
        });
        assert_eq!(
            deserialized,
            serde_json::from_value::<AuthConfig>(explicit_sentinel).unwrap()
        );
    }

    // Slot keys: dynamic slots are issuer-namespaced and structurally distinct
    // from any explicit client_id slot, even one using the sentinel string.
    let dynamic_slot = AuthCredentialKey::with_issuer(
        instance_id("alpha"),
        Some("https://mcp.example/mcp".to_string()),
        None,
        "dynamic",
        Vec::from([] as [String; 0]),
        None,
        Some("https://issuer.example".to_string()),
    );
    let explicit_sentinel_slot = AuthCredentialKey::new(
        instance_id("alpha"),
        Some("https://mcp.example/mcp".to_string()),
        None,
        "dynamic",
        Vec::from([] as [String; 0]),
        None,
    );
    let other_issuer_slot = AuthCredentialKey::with_issuer(
        instance_id("alpha"),
        Some("https://mcp.example/mcp".to_string()),
        None,
        "dynamic",
        Vec::from([] as [String; 0]),
        None,
        Some("https://other.example".to_string()),
    );
    assert_ne!(
        dynamic_slot.storage_id(),
        explicit_sentinel_slot.storage_id()
    );
    assert_ne!(dynamic_slot.storage_id(), other_issuer_slot.storage_id());
    // Legacy compatibility: explicit slots serialize without an issuer field,
    // byte-identical to keys written by earlier versions.
    let serialized = serde_json::to_value(&explicit_sentinel_slot).unwrap();
    assert!(serialized.get("issuer").is_none());
    assert!(serialized.get("client_id").is_some());
}

/// Dynamic slots are always issuer-namespaced: keying a dynamic config
/// without an issuer fails loudly instead of falling back to an issuer-less
/// slot that an explicit `client_id = "dynamic"` could share. Explicit
/// sentinel configs keep the legacy issuer-less key and never mix with the
/// dynamic slot.
#[test]
fn dynamic_slots_require_issuer_and_explicit_sentinel_stays_issuer_less() {
    use super::coordinator::credential_key;

    let dynamic = dynamic_auth_config();
    let base_url = "https://mcp.example/mcp";
    let dynamic_key = credential_key(
        instance_id("alpha"),
        base_url,
        &dynamic,
        Some("https://issuer.example"),
    )
    .expect("dynamic keying with an issuer must succeed");
    let serialized = serde_json::to_value(&dynamic_key).unwrap();
    assert_eq!(
        serialized.get("issuer"),
        Some(&serde_json::Value::String(
            "https://issuer.example".to_string()
        ))
    );

    // No issuer → no fallback slot: the operation fails loudly.
    let error = credential_key(instance_id("alpha"), base_url, &dynamic, None)
        .expect_err("dynamic keying without an issuer must fail");
    assert!(
        matches!(error, crate::auth::AuthError::InvalidConfig(_)),
        "got: {error:?}"
    );

    // Explicit flows with the sentinel client_id stay legal and issuer-less;
    // their slots never mix with the dynamic slot.
    for explicit in [
        serde_json::json!({
            "type": "oauth_client_credentials",
            "client_id": "dynamic"
        }),
        serde_json::json!({
            "type": "oauth_authorization_code",
            "client_id": "dynamic",
            "redirect_uri": "http://127.0.0.1:8787/oauth/callback"
        }),
    ] {
        let config = serde_json::from_value::<AuthConfig>(explicit).unwrap();
        let explicit_key = credential_key(instance_id("alpha"), base_url, &config, None)
            .expect("explicit keying needs no issuer");
        let serialized = serde_json::to_value(&explicit_key).unwrap();
        assert!(serialized.get("issuer").is_none());
        assert_ne!(dynamic_key.storage_id(), explicit_key.storage_id());
    }
}

#[tokio::test]
async fn dynamic_registration_login_registers_once_and_reuses_after_rebuild() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        registration_endpoint: Some("https://issuer.example/register".to_string()),
        publish_discovery: true,
        ..Default::default()
    });
    let keyring = test_keyring();
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "dynamic-reg").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        keyring.clone(),
        oauth_client.clone(),
        state_manager.clone(),
    )
    .unwrap();
    let auth = dynamic_auth_config();
    let base_url = "https://mcp.example/mcp";

    let start = coordinator
        .begin_authorization(instance_id, base_url, &auth)
        .await
        .unwrap();
    assert_eq!(oauth_client.register_call_count(), 1);
    let query = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>();
    // The authorization URL carries the dynamically assigned client id.
    assert_eq!(
        query.get("client_id").map(String::as_str),
        Some("dyn-client-123")
    );
    let state = query.get("state").cloned().expect("csrf state in URL");
    assert!(query.contains_key("code_challenge"));

    let registration = oauth_client.register_bodies.lock().unwrap()[0].clone();
    assert_eq!(
        registration.get("client_name"),
        Some(&serde_json::Value::String("mcpstore".to_string()))
    );
    assert_eq!(
        registration.get("token_endpoint_auth_method"),
        Some(&serde_json::Value::String("none".to_string()))
    );

    coordinator
        .complete_authorization_callback(instance_id, "the-code", &state, None)
        .await
        .unwrap();
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Authenticated
    );
    assert_eq!(oauth_client.register_call_count(), 1);

    let token_form = oauth_client.token_forms.lock().unwrap()[0].clone();
    assert_eq!(
        token_form.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(
        token_form.get("client_id").map(String::as_str),
        Some("dyn-client-123")
    );
    assert_eq!(token_form.get("code").map(String::as_str), Some("the-code"));
    assert!(token_form.contains_key("code_verifier"));

    // Rebuilding the coordinator (daemon restart) must reuse the stored
    // registration + tokens: no second registration, token available.
    let rebuilt = AuthCoordinator::for_tests_with_oauth_http_client(
        keyring,
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();
    let manager = rebuilt
        .prepare_http_authorization(instance_id, base_url, &auth)
        .await
        .unwrap();
    assert_eq!(
        manager.get_access_token().await.unwrap(),
        "dyn-access-token"
    );
    assert_eq!(rebuilt.status(instance_id).await, AuthStatus::Authenticated);
    assert_eq!(oauth_client.register_call_count(), 1);
}

#[tokio::test]
async fn dynamic_registration_guides_preregistration_without_registration_endpoint() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        registration_endpoint: None,
        publish_discovery: true,
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "dynamic-no-reg").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();

    let error = coordinator
        .begin_authorization(
            instance_id,
            "https://mcp.example/mcp",
            &dynamic_auth_config(),
        )
        .await
        .unwrap_err();
    let AuthError::InvalidConfig(message) = error else {
        panic!("expected InvalidConfig, got {error:?}");
    };
    assert!(message.contains("pre-register"), "message: {message}");
    assert_eq!(oauth_client.register_call_count(), 0);
}

#[tokio::test]
async fn dynamic_registration_rejects_undiscovered_metadata_and_insecure_endpoints() {
    // Nothing published: the legacy synthesized endpoints must never be used
    // for registration.
    let undiscovered = Arc::new(DynamicRegOAuthClient {
        publish_discovery: false,
        registration_endpoint: Some("https://mcp.example/register".to_string()),
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "dynamic-undiscovered").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        undiscovered.clone(),
        state_manager,
    )
    .unwrap();
    let error = coordinator
        .begin_authorization(
            instance_id,
            "https://mcp.example/mcp",
            &dynamic_auth_config(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AuthError::InvalidConfig(_)));
    assert_eq!(undiscovered.register_call_count(), 0);

    // A plain-HTTP registration endpoint outside loopback is rejected before
    // any registration request leaves.
    let insecure = Arc::new(DynamicRegOAuthClient {
        publish_discovery: true,
        registration_endpoint: Some("http://issuer.example/register".to_string()),
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "dynamic-insecure").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        insecure.clone(),
        state_manager,
    )
    .unwrap();
    let error = coordinator
        .begin_authorization(
            instance_id,
            "https://mcp.example/mcp",
            &dynamic_auth_config(),
        )
        .await
        .unwrap_err();
    let AuthError::InvalidConfig(message) = error else {
        panic!("expected InvalidConfig, got {error:?}");
    };
    assert!(message.contains("HTTPS"), "message: {message}");
    assert_eq!(insecure.register_call_count(), 0);
}

#[tokio::test]
async fn dynamic_registration_accepts_loopback_http_registration_endpoint() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        publish_discovery: true,
        registration_endpoint: Some("http://127.0.0.1:8788/register".to_string()),
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "dynamic-loopback").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();

    let start = coordinator
        .begin_authorization(
            instance_id,
            "https://mcp.example/mcp",
            &dynamic_auth_config(),
        )
        .await
        .unwrap();
    let query = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>();
    assert_eq!(
        query.get("client_id").map(String::as_str),
        Some("dyn-client-123")
    );
    assert_eq!(oauth_client.register_call_count(), 1);
}

#[tokio::test]
async fn explicit_client_id_never_triggers_dynamic_registration() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        publish_discovery: true,
        registration_endpoint: Some("https://issuer.example/register".to_string()),
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "explicit-client").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager,
    )
    .unwrap();
    let auth: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_authorization_code",
        "client_id": "pre-registered"
    }))
    .unwrap();

    let start = coordinator
        .begin_authorization(instance_id, "https://mcp.example/mcp", &auth)
        .await
        .unwrap();
    let query = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>();
    assert_eq!(
        query.get("client_id").map(String::as_str),
        Some("pre-registered")
    );
    assert_eq!(oauth_client.register_call_count(), 0);
}

#[tokio::test]
async fn connecting_with_dynamic_config_never_registers_without_user_login() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        publish_discovery: true,
        registration_endpoint: Some("https://issuer.example/register".to_string()),
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "dynamic-connect").await;
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager.clone(),
    )
    .unwrap();
    let auth = dynamic_auth_config();

    // The connect/refresh paths classify a missing login without ever
    // registering: registration only happens through begin_authorization.
    let error = match coordinator
        .prepare_http_authorization(instance_id, "https://mcp.example/mcp", &auth)
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("connect must not succeed without a completed login"),
    };
    assert!(matches!(error, AuthError::Required(_)));
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Unauthenticated
    );
    let error = coordinator
        .refresh(instance_id, "https://mcp.example/mcp", &auth)
        .await
        .unwrap_err();
    assert!(matches!(error, AuthError::RefreshFailed));
    assert_eq!(oauth_client.register_call_count(), 0);
    assert!(
        !coordinator
            .status_view(instance_id, &auth)
            .await
            .last_identity_rejected,
        "no login completed, so no identity was rejected"
    );
}

const TEST_RSA_PRIVATE_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCJRLsJP9477ViY
DNLZsxZImyGh8axjlvwhhNPuEfnQotshElqMYg3yVJUK01vwP3HAb43rfPNBi63M
7zj8yvjF9OVaowmrVWvh1jY2PATToN2o8fjvE8DnXAiUrwTwLnj+7TA39BQB2z1r
2BXNl2jL9Xdy25seOOu6xKtkRyRJ6GNtUuFC1JRTlnb9maHJd5XOY2k2DqgtD0zg
9Yy9Sf8cFJIK2n54K4Iry3oqm23NVB7E/PIZmpg2O12XxIlYcz6lWAm/FPKDqD2R
96W0NH34lVtq9HGJyl0huWeWKFryxuDGGl2Xg0Bn3tyOtS3b5/hEn60UVaTsJbnQ
uU0Es1fnAgMBAAECggEAFHhXQLKxZD6+8p8dmxENq9J/36O9FqA6RZCxKV8CjIjv
ZE1ViyVyOVGWD6Zjnv5ZwHNCTDxMFa8L7N7odiuZ5qy1voryqFtq5PjqCQjGmtKc
oOhDZvpgpCqBgxQIiKgS1h1ZOUw2PEKitGA7JszDTYBztCv97rIEAUxOgiaTyaDc
sWLGxsbt+x3P4+egHn86Y296FR/E+rrRdZU01W5V939/eTBsMqiahICPtIMmuo0F
NV8o+Mv6WHapgzj2nwOi+K8rgYPqZdHlIh96yiP1voLj+otnj5pyOegCYp3Bu80+
FDd/JGogYVo2ZXLGnxV1kKSLtaHZgz03aQsJyvam+QKBgQDBfnOCdRAV07YZyGMs
VkUa4Z2JkiHEy4B0x0qhdAZv4yrDLfkUxhF/locSfkq4MsbdDwzkytBkgKnkBXPz
c1ZTw3bLJHJY6pU7JAY5BcUY/wl25kithty9TQtzKgASGJ281zHndQqQEzTC0Cx8
MgFcCVMocH719SeNJbgI5nLQqQKBgQC1nIynU0c49Qfpqf/Aazq7/cWp38hsV3li
25VH0EFnze/vEodmSdCQ1QWRhmy/kLfUGYJyUoYaJk7KHgWjrZVS4dvTe4S+yre3
HctvwYzjQfTrHvHQmhX7HfFbm1VuB2cs94heEsGyg511sLmhsXpBEsB1F+zdulI4
DAMVB5zuDwKBgEkli3cq19zYfwO6LDuLlW43Ej36f0eNAs+is0Tbvr83amgEjh/b
TKwl9IP6ODbwAxt4YBBx11vXA+KOaSoEVQMvZk4fRhb0/1svICcYVk0/xI0tOxZW
YEYzxPtRSluM8Lx9wYDVTxvuFsj6t4ZvxPHNGKG1/Vjvx3blZm/+5jKZAoGAFGX2
AmE/Ma2L6vnWKQWiPjU9u1vQRiL5Flp1hPBmOEOQPHkHTjziOTJEAtlnY4jcrO0E
ktSkDVHaLad7mKvJhtqpdzJ7cXaRdfbZv76slWX2HWaHYJe9+kudrV1gFhCszQcs
gOx4ZxWTXQGxh/DIO4DgrwY1652e2H645ebKAI8CgYEAuS1uLivMnMq/qZ7tZZcH
1wNScMgC//FnLdDCym798kmcdV206cwFpNDjGVIoAzu6NLCP1ZXoIAV3tpy5xutX
4aJhudwgENuY3/dA/Ctg/z+gdrTORZArJk/wPbaDZl50z2IAAZOKIsE4j2dMjhuv
KQ5gIE4DfZfX//DZbSy2UiQ=
-----END PRIVATE KEY-----"#;

#[derive(Default)]
struct PrivateKeyJwtOAuthClient {
    token_form: Mutex<Option<HashMap<String, String>>>,
}

impl rmcp::transport::auth::OAuthHttpClient for PrivateKeyJwtOAuthClient {
    fn execute(
        &self,
        request: rmcp::transport::auth::OAuthHttpRequest,
    ) -> rmcp::transport::auth::OAuthHttpClientFuture<'_> {
        let uri = request.request.uri().to_string();
        let response = if uri == "https://mcp.example/mcp" {
            http::Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(
                    http::header::WWW_AUTHENTICATE,
                    r#"Bearer resource_metadata="https://mcp.example/.well-known/oauth-protected-resource""#,
                )
                .body(Vec::new())
                .unwrap()
        } else if uri == "https://mcp.example/.well-known/oauth-protected-resource" {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "resource": "https://mcp.example/mcp",
                        "authorization_servers": ["https://issuer.example"]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else if uri == "https://issuer.example/.well-known/oauth-authorization-server" {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "issuer": "https://issuer.example",
                        "authorization_endpoint": "https://issuer.example/authorize",
                        "token_endpoint": "https://issuer.example/token",
                        "response_types_supported": ["code"],
                        "token_endpoint_auth_methods_supported": ["private_key_jwt"],
                        "token_endpoint_auth_signing_alg_values_supported": ["RS256"]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else if uri == "https://issuer.example/token" {
            let request_url = reqwest::Url::parse(&format!(
                "https://fixture.invalid/?{}",
                String::from_utf8_lossy(request.request.body())
            ))
            .unwrap();
            let form = request_url
                .query_pairs()
                .into_owned()
                .collect::<HashMap<_, _>>();
            *self.token_form.lock().unwrap() = Some(form);
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "access_token": "private-jwt-access-token",
                        "token_type": "Bearer",
                        "expires_in": 3600,
                        "scope": "tools.call"
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else {
            http::Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Vec::new())
                .unwrap()
        };
        Box::pin(async move { Ok(response) })
    }
}

#[tokio::test]
async fn private_key_jwt_uses_rmcp_official_client_credentials_flow() {
    use base64::Engine;

    let oauth_client = Arc::new(PrivateKeyJwtOAuthClient::default());
    let instance_id = instance_id("private-key-jwt");
    let state_manager = test_state_manager();
    state_manager
        .create(ServiceState::new(
            instance_id,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        oauth_client.clone(),
        state_manager.clone(),
    )
    .unwrap();
    let mcp_url = "https://mcp.example/mcp";
    let auth: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_client_credentials",
        "client_id": "machine-client",
        "scopes": ["tools.call"],
        "client_auth_method": "private_key_jwt",
        "jwt_signing_algorithm": "rs256"
    }))
    .unwrap();

    coordinator
        .save_private_key(
            instance_id,
            mcp_url,
            &auth,
            PrivateKey::new(TEST_RSA_PRIVATE_KEY.as_bytes().to_vec()),
        )
        .await
        .unwrap();
    let manager = coordinator
        .prepare_http_authorization(instance_id, mcp_url, &auth)
        .await
        .unwrap();
    assert_eq!(
        manager.get_access_token().await.unwrap(),
        "private-jwt-access-token"
    );

    let form = oauth_client.token_form.lock().unwrap().clone().unwrap();
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("client_credentials")
    );
    assert_eq!(
        form.get("client_assertion_type").map(String::as_str),
        Some("urn:ietf:params:oauth:client-assertion-type:jwt-bearer")
    );
    assert_eq!(form.get("resource").map(String::as_str), Some(mcp_url));
    assert!(!form.contains_key("client_id"));

    let assertion = form.get("client_assertion").unwrap();
    let segments = assertion.split('.').collect::<Vec<_>>();
    assert_eq!(segments.len(), 3);
    let header: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(segments[0])
            .unwrap(),
    )
    .unwrap();
    let claims: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(segments[1])
            .unwrap(),
    )
    .unwrap();
    assert_eq!(header["alg"], "RS256");
    assert_eq!(claims["sub"], "machine-client");
    assert_eq!(claims["aud"], "https://issuer.example");
}

async fn flow_test_coordinator(
    oauth_client: Arc<dyn rmcp::transport::auth::OAuthHttpClient>,
    state_manager: Arc<crate::state::ServiceStateManager>,
) -> AuthCoordinator {
    AuthCoordinator::for_tests_with_oauth_http_client(test_keyring(), oauth_client, state_manager)
        .unwrap()
}

/// Timeout/denial recovery is generation-bound: abandoning with the flow's
/// own CSRF state restores the pre-flow auth state, a foreign state is a
/// no-op, and a repeat abandon finds no pending flow and changes nothing.
#[tokio::test]
async fn abandoned_authorization_restores_pre_flow_state_and_is_generation_bound() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        publish_discovery: true,
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "abandon-restore").await;
    let coordinator = flow_test_coordinator(oauth_client, state_manager).await;
    let auth = authorization_code_config();

    // Retry while the first authorization is still waiting on the browser.
    let first = coordinator
        .begin_authorization(instance_id, "https://mcp.example/mcp", &auth)
        .await
        .unwrap();
    let start = coordinator
        .begin_authorization(instance_id, "https://mcp.example/mcp", &auth)
        .await
        .unwrap();
    let url_state = url::Url::parse(&start.authorization_url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect::<HashMap<_, _>>()
        .remove("state")
        .expect("csrf state in URL");
    assert_eq!(start.expected_state().as_deref(), Some(url_state.as_str()));
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Authorizing
    );

    // A stale abandon (wrong generation) must not cancel the pending flow.
    coordinator
        .abandon_authorization(instance_id, first.expected_state().as_deref())
        .await;
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Authorizing
    );

    // The flow's own timeout/denial restores the pre-flow state.
    coordinator
        .abandon_authorization(instance_id, Some(&url_state))
        .await;
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::NotRequired
    );

    // A second abandon finds no pending flow and changes nothing.
    coordinator
        .abandon_authorization(instance_id, Some(&url_state))
        .await;
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::NotRequired
    );
}

/// A callback whose state does not match the pending flow must not consume
/// the session (the real callback still completes afterwards), and a
/// duplicated browser request after completion must not stomp the recorded
/// state.
#[tokio::test]
async fn stale_callback_leaves_pending_and_completed_flows_intact() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        publish_discovery: true,
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "stale-callback").await;
    let coordinator = flow_test_coordinator(oauth_client, state_manager).await;
    let auth = authorization_code_config();

    let start = coordinator
        .begin_authorization(instance_id, "https://mcp.example/mcp", &auth)
        .await
        .unwrap();
    let expected_state = start.expected_state().expect("csrf state captured");

    let error = coordinator
        .complete_authorization_callback(instance_id, "the-code", "foreign-state", None)
        .await
        .unwrap_err();
    assert!(matches!(error, AuthError::CallbackRejected));
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Authorizing
    );

    // The legitimate callback completes the flow on the surviving session.
    coordinator
        .complete_authorization_callback(instance_id, "the-code", &expected_state, None)
        .await
        .unwrap();
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Authenticated
    );

    // A duplicated browser request after completion is rejected without
    // touching the state a completed flow just recorded.
    let error = coordinator
        .complete_authorization_callback(instance_id, "the-code", &expected_state, None)
        .await
        .unwrap_err();
    assert!(matches!(error, AuthError::CallbackRejected));
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Authenticated
    );
}

/// An abandoned scope upgrade falls back to the upgrade-required prompt with
/// the scope that started the upgrade, not to a stuck "authorizing".
#[tokio::test]
async fn abandoned_scope_upgrade_restores_upgrade_required_with_scope() {
    let oauth_client = Arc::new(DynamicRegOAuthClient {
        publish_discovery: true,
        ..Default::default()
    });
    let state_manager = test_state_manager();
    let instance_id = seeded_instance(&state_manager, "abandon-scope-upgrade").await;
    let coordinator = flow_test_coordinator(oauth_client, state_manager).await;
    let auth = authorization_code_config();
    let base_url = "https://mcp.example/mcp";

    // Seed credentials so the scope-upgrade flow can start from a logged-in
    // session.
    let key = AuthCredentialKey::new(
        instance_id,
        Some(base_url.to_string()),
        None,
        "client-1",
        ["tools.read".to_string()],
        None,
    );
    coordinator
        .credential_store(&key)
        .save(stored_credentials())
        .await
        .unwrap();

    let start = coordinator
        .begin_scope_upgrade(instance_id, base_url, &auth, "tools.call")
        .await
        .unwrap();
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::Authorizing
    );

    coordinator
        .abandon_authorization(instance_id, start.expected_state().as_deref())
        .await;
    assert_eq!(
        coordinator.status(instance_id).await,
        AuthStatus::ScopeUpgradeRequired
    );
    assert_eq!(
        coordinator.required_scope(instance_id).await,
        Some("tools.call".to_string())
    );
}

/// Metadata-only OAuthHttpClient: serves the discovery chain for the
/// jwt-bearer fixture. The token exchange itself rides raw reqwest against a
/// real loopback server, not this client.
struct JwtBearerMetadataClient;

impl rmcp::transport::auth::OAuthHttpClient for JwtBearerMetadataClient {
    fn execute(
        &self,
        request: rmcp::transport::auth::OAuthHttpRequest,
    ) -> rmcp::transport::auth::OAuthHttpClientFuture<'_> {
        let uri = request.request.uri().to_string();
        let response = if uri == "https://mcp.example/mcp" {
            http::Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(
                    http::header::WWW_AUTHENTICATE,
                    r#"Bearer resource_metadata="https://mcp.example/.well-known/oauth-protected-resource""#,
                )
                .body(Vec::new())
                .unwrap()
        } else if uri == "https://mcp.example/.well-known/oauth-protected-resource" {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "resource": "https://mcp.example/mcp",
                        "authorization_servers": ["https://issuer.example"]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else if uri == "https://issuer.example/.well-known/oauth-authorization-server" {
            http::Response::builder()
                .status(StatusCode::OK)
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(
                    serde_json::to_vec(&serde_json::json!({
                        "issuer": "https://issuer.example",
                        "authorization_endpoint": "https://issuer.example/authorize",
                        "token_endpoint": "https://issuer.example/token",
                        "response_types_supported": ["code"]
                    }))
                    .unwrap(),
                )
                .unwrap()
        } else {
            http::Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Vec::new())
                .unwrap()
        };
        Box::pin(async move { Ok(response) })
    }
}

/// The jwt-bearer grant end to end: a locally minted ID-JAG is exchanged at
/// the configured token endpoint over real HTTP, the returned token lands in
/// the standard credential store, and the trace records assertion + exchange.
#[tokio::test]
async fn jwt_bearer_mints_and_exchanges_the_assertion_end_to_end() {
    use base64::Engine;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let token_endpoint = format!("http://{}/token", listener.local_addr().unwrap());
    let captured = Arc::new(Mutex::new(None::<HashMap<String, String>>));
    let sink = captured.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];
        loop {
            let read = socket.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read]);
            let Some(headers_end) = buf
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|position| position + 4)
            else {
                continue;
            };
            let length = buf[..headers_end]
                .split(|byte| *byte == b'\n')
                .find_map(|line| {
                    if line
                        .trim_ascii()
                        .to_ascii_lowercase()
                        .starts_with(b"content-length")
                    {
                        let value = line.split(|byte| *byte == b':').nth(1)?;
                        return Some(
                            String::from_utf8_lossy(value)
                                .trim()
                                .parse::<usize>()
                                .unwrap(),
                        );
                    }
                    None
                })
                .unwrap_or(0);
            if buf.len() >= headers_end + length {
                break;
            }
        }
        let headers_end = buf
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let body = String::from_utf8_lossy(&buf[headers_end..]).to_string();
        let url = reqwest::Url::parse(&format!("http://fixture.invalid/?{body}")).unwrap();
        *sink.lock().unwrap() = Some(url.query_pairs().into_owned().collect::<HashMap<_, _>>());
        let payload = serde_json::json!({
            "access_token": "jwt-bearer-access-token",
            "token_type": "Bearer",
            "expires_in": 3600
        });
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            payload.to_string().len(),
            payload
        );
        use tokio::io::AsyncWriteExt;
        let _ = socket.write_all(response.as_bytes()).await;
    });

    let instance_id = instance_id("jwt-bearer");
    let state_manager = test_state_manager();
    state_manager
        .create(ServiceState::new(
            instance_id,
            "test".to_string(),
            ScopeRef::Store,
            DesiredState::Stopped,
            AuthState::NotRequired,
            0,
        ))
        .await
        .unwrap();
    let coordinator = AuthCoordinator::for_tests_with_oauth_http_client(
        test_keyring(),
        Arc::new(JwtBearerMetadataClient),
        state_manager.clone(),
    )
    .unwrap();
    let mcp_url = "https://mcp.example/mcp";
    let auth: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_jwt_bearer",
        "client_id": "cross-app-client",
        "subject": "alice@example",
        "token_endpoint": token_endpoint,
        "scopes": ["tools.call"],
        "email": "alice@example"
    }))
    .unwrap();

    coordinator
        .save_private_key(
            instance_id,
            mcp_url,
            &auth,
            PrivateKey::new(TEST_RSA_PRIVATE_KEY.as_bytes().to_vec()),
        )
        .await
        .unwrap();
    let manager = coordinator
        .prepare_http_authorization(instance_id, mcp_url, &auth)
        .await
        .unwrap();
    assert_eq!(
        manager.get_access_token().await.unwrap(),
        "jwt-bearer-access-token"
    );
    server.await.unwrap();

    let form = captured.lock().unwrap().clone().unwrap();
    assert_eq!(
        form.get("grant_type").map(String::as_str),
        Some("urn:ietf:params:oauth:grant-type:jwt-bearer")
    );
    assert_eq!(
        form.get("client_id").map(String::as_str),
        Some("cross-app-client")
    );
    assert_eq!(form.get("scope").map(String::as_str), Some("tools.call"));
    assert_eq!(form.get("resource").map(String::as_str), Some(mcp_url));
    assert!(!form.contains_key("client_secret"));

    let assertion = form.get("assertion").unwrap();
    let segments = assertion.split('.').collect::<Vec<_>>();
    assert_eq!(segments.len(), 3);
    let decode = |segment: &str| -> serde_json::Value {
        serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(segment)
                .unwrap(),
        )
        .unwrap()
    };
    let header = decode(segments[0]);
    let claims = decode(segments[1]);
    assert_eq!(header["typ"], "oauth-id-jag+jwt");
    assert_eq!(header["alg"], "RS256");
    assert_eq!(claims["iss"], "cross-app-client");
    assert_eq!(claims["sub"], "alice@example");
    assert_eq!(claims["aud"], "https://issuer.example");
    assert_eq!(claims["client_id"], "cross-app-client");
    assert_eq!(claims["email"], "alice@example");
    assert_eq!(claims["resource"], mcp_url);
    assert_eq!(claims["scope"], "tools.call");
    assert!(claims["exp"].as_u64().unwrap() > claims["iat"].as_u64().unwrap());
    assert!(!claims["jti"].as_str().unwrap().is_empty());

    let view = coordinator.status_view(instance_id, &auth).await;
    let steps: Vec<_> = view
        .trace
        .iter()
        .filter(|step| step.operation == "jwt_bearer")
        .map(|step| (step.step.as_str(), step.outcome.as_str()))
        .collect();
    assert!(steps.contains(&("assertion", "ok")));
    assert!(steps.contains(&("exchange", "ok")));
}

/// The exchange form body mirrors the MCPJam reference `buildJwtBearerBody`:
/// populated fields only, Basic auth url-encodes per RFC 6749 §2.3.1.
#[test]
fn jwt_bearer_body_and_basic_auth_follow_the_reference_shape() {
    use base64::Engine;

    let auth: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_jwt_bearer",
        "client_id": "cross-app-client",
        "subject": "alice@example",
        "token_endpoint": "https://issuer.example/token"
    }))
    .unwrap();
    let AuthConfig::OAuthJwtBearer(config) = &auth else {
        panic!("expected the jwt-bearer grant");
    };
    let pairs = super::jwt_bearer::build_jwt_bearer_body(config, "the.assertion", "");
    assert_eq!(
        pairs,
        vec![
            (
                "grant_type".to_string(),
                "urn:ietf:params:oauth:grant-type:jwt-bearer".to_string()
            ),
            ("assertion".to_string(), "the.assertion".to_string()),
            ("client_id".to_string(), "cross-app-client".to_string()),
        ]
    );

    assert_eq!(
        super::jwt_bearer::basic_auth_header("user:one", "pass/word"),
        // RFC 6749 §2.3.1: url-encode both values before joining and encoding.
        base64::engine::general_purpose::STANDARD.encode("user%3Aone:pass%2Fword")
    );
}

/// The configured token endpoint is mandatory, HTTPS-only (loopback HTTP
/// excepted), and the grant round-trips through the scoped config.
#[test]
fn oauth_jwt_bearer_config_validates_the_token_endpoint() {
    let good: AuthConfig = serde_json::from_value(serde_json::json!({
        "type": "oauth_jwt_bearer",
        "client_id": "cross-app-client",
        "subject": "alice@example",
        "token_endpoint": "http://127.0.0.1:9999/token",
        "issuer": "https://idp.example",
        "client_auth_method": "client_secret_basic",
        "jwt_signing_algorithm": "es256"
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(&good).unwrap(),
        serde_json::json!({
            "type": "oauth_jwt_bearer",
            "client_id": "cross-app-client",
            "subject": "alice@example",
            "token_endpoint": "http://127.0.0.1:9999/token",
            "issuer": "https://idp.example",
            "client_auth_method": "client_secret_basic",
            "jwt_signing_algorithm": "es256"
        })
    );
    for (endpoint, reason) in [
        ("http://issuer.example/token", "plain HTTP off loopback"),
        ("", "empty"),
    ] {
        let error = serde_json::from_value::<AuthConfig>(serde_json::json!({
            "type": "oauth_jwt_bearer",
            "client_id": "cross-app-client",
            "subject": "alice@example",
            "token_endpoint": endpoint
        }))
        .unwrap_err();
        assert!(
            format!("{error}").contains("token_endpoint"),
            "{reason} should reject with a token_endpoint error, got: {error}"
        );
    }
}
