use crate::auth::{AuthCoordinator, AuthError};
use crate::config::ServerConfig;
use crate::error::{Error, ErrorContext, FailureCode};
use crate::identity::InstanceId;
use crate::telemetry::FrameTelemetry;
use crate::transport::client::McpClient;
use crate::transport::handler::McpStoreClientHandler;
use crate::transport::oauth::McpStoreOAuthClient;
use crate::transport::observed_http::ObservedHttpClient;
use crate::transport::telemetry_transport::TelemetryTransport;

use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;

/// Every connection failure funnels through here so the log always carries the
/// service and URL alongside the error.
fn connect_failed(
    instance_id: InstanceId,
    service: &str,
    url: &str,
    code: FailureCode,
    error: String,
) -> Error {
    tracing::warn!(
        target: "mcpstore::transport::http",
        service,
        url,
        error = %error,
        "http connect failed"
    );
    Error::new(code, error).with_context(ErrorContext::Service {
        instance_id,
        service_name: service.to_string(),
    })
}

/// Bound the TCP/TLS phase of every HTTP request during a connect. Without
/// this a remote that black-holes connections (firewall drop, DNS half-answer)
/// holds the transport open for the OS-level timeout (~75s on macOS) and the
/// detached request task outlives the daemon's own connect timeout.
const HTTP_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub(super) async fn connect(
    instance_id: InstanceId,
    name: &str,
    server_config: &ServerConfig,
    auth_coordinator: &AuthCoordinator,
    handler: McpStoreClientHandler,
    frame_telemetry: Option<std::sync::Arc<dyn FrameTelemetry>>,
    capture_frame_payload: bool,
) -> crate::error::Result<McpClient> {
    let config = server_config;
    let url = config.url.as_deref().ok_or_else(|| {
        connect_failed(
            instance_id,
            name,
            "unset",
            FailureCode::ConnectionUnsupported,
            format!("Service {name} missing url field"),
        )
    })?;

    let mut custom_headers = std::collections::HashMap::new();
    for (key, value) in &config.headers {
        let header_name = ::http::HeaderName::from_bytes(key.as_bytes()).map_err(|err| {
            connect_failed(
                instance_id,
                name,
                url,
                FailureCode::ConfigInvalid,
                format!("Invalid HTTP header name '{key}': {err}"),
            )
        })?;
        let header_value = ::http::HeaderValue::from_str(value).map_err(|err| {
            connect_failed(
                instance_id,
                name,
                url,
                FailureCode::ConfigInvalid,
                format!("Invalid HTTP header value '{value}': {err}"),
            )
        })?;
        custom_headers.insert(header_name, header_value);
    }

    let transport_config = StreamableHttpClientTransportConfig::with_uri(url.to_string())
        .custom_headers(custom_headers.clone());

    // OAuth is required whenever a grant is configured; Auto without a
    // grant never enters this branch and connects anonymously, with a
    // server challenge surfacing the login path instead of failing up
    // front. A stored grant (explicit config or materialized by the
    // sign-in click) always means the OAuth path is intended.
    let mut authorization_manager = None;
    if !server_config.auth.is_none() {
        match auth_coordinator
            .prepare_http_authorization(instance_id, url, &server_config.auth)
            .await
        {
            Ok(manager) => authorization_manager = Some(manager),
            Err(AuthError::Required(required)) => {
                return Err(
                    Error::new(FailureCode::ConnectionAuthRequired, required.to_string())
                        .with_context(ErrorContext::Auth { required }),
                );
            }
            // The error keeps its own class: a missing keyring value, an
            // unusable config, and a token endpoint rejection each point at a
            // different fix than a provider outage.
            Err(other) => {
                return Err(connect_failed(
                    instance_id,
                    name,
                    url,
                    FailureCode::from(&other),
                    format!("OAuth preparation failed for service {name}: {other}"),
                ));
            }
        }
    }

    let Some(authorization_manager) = authorization_manager else {
        return connect_anonymous(
            instance_id,
            name,
            url,
            transport_config,
            auth_coordinator,
            handler,
            server_config,
            frame_telemetry,
            capture_frame_payload,
        )
        .await;
    };

    let http_client = reqwest::Client::builder()
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .build()
        .map_err(|error| {
            connect_failed(
                instance_id,
                name,
                url,
                FailureCode::Internal,
                format!("HTTP client initialization failed: {error}"),
            )
        })?;
    let oauth_client = McpStoreOAuthClient::new(
        ObservedHttpClient::new(http_client, instance_id),
        authorization_manager,
        auth_coordinator.clone(),
        instance_id,
        url,
        server_config.auth.clone(),
    );
    let transport = StreamableHttpClientTransport::with_client(oauth_client, transport_config);
    let transport = TelemetryTransport::wrap(
        transport,
        frame_telemetry,
        capture_frame_payload,
        instance_id,
        name.to_string(),
        "streamable-http",
    );

    let lifecycle_mode = crate::transport::client_lifecycle_mode(
        server_config.handshake_mode(),
        server_config.protocol_version(),
    )
    .map_err(|message| {
        connect_failed(instance_id, name, url, FailureCode::ConfigInvalid, message)
    })?;

    match rmcp::service::serve_client_with_lifecycle(handler, transport, lifecycle_mode).await {
        Ok(client) => Ok(client),
        Err(error) => match auth_coordinator.status(instance_id).await {
            crate::auth::AuthStatus::Unauthenticated => Err(Error::new(
                FailureCode::ConnectionAuthRequired,
                auth_coordinator
                    .auth_required(instance_id, &server_config.auth)
                    .to_string(),
            )
            .with_context(ErrorContext::Auth {
                required: auth_coordinator.auth_required(instance_id, &server_config.auth),
            })),
            crate::auth::AuthStatus::ScopeUpgradeRequired => {
                let required_scope = auth_coordinator.required_scope(instance_id).await;
                tracing::warn!(
                    target: "mcpstore::transport::http",
                    service = name,
                    url,
                    "http connect failed: connection_scope"
                );
                Err(Error::new(
                    FailureCode::ConnectionScope,
                    format!(
                        "insufficient OAuth scope for service {name}, required: {required_scope:?}"
                    ),
                )
                .with_context(ErrorContext::Scope {
                    instance_id,
                    required_scope,
                }))
            }
            _ => {
                tracing::warn!(
                    target: "mcpstore::transport::http",
                    service = name,
                    url,
                    error = %error,
                    "http connect failed"
                );
                Err(crate::transport::handshake_error(
                    server_config.handshake_mode(),
                    error,
                ))
            }
        },
    }
}

/// Anonymous streamable HTTP connect: no authorization manager, the request
/// goes out without a bearer token. The handshake's own 401 challenge is the
/// authoritative discovery hint for the OAuth login that may follow.
#[allow(clippy::too_many_arguments)]
async fn connect_anonymous(
    instance_id: InstanceId,
    name: &str,
    url: &str,
    transport_config: StreamableHttpClientTransportConfig,
    auth_coordinator: &AuthCoordinator,
    handler: McpStoreClientHandler,
    server_config: &ServerConfig,
    frame_telemetry: Option<std::sync::Arc<dyn FrameTelemetry>>,
    capture_frame_payload: bool,
) -> crate::error::Result<McpClient> {
    let http_client = reqwest::Client::builder()
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .build()
        .map_err(|error| {
            connect_failed(
                instance_id,
                name,
                url,
                FailureCode::Internal,
                format!("HTTP client initialization failed: {error}"),
            )
        })?;
    let http_client = ObservedHttpClient::new(http_client, instance_id);
    let transport = StreamableHttpClientTransport::with_client(http_client, transport_config);
    let transport = TelemetryTransport::wrap(
        transport,
        frame_telemetry,
        capture_frame_payload,
        instance_id,
        name.to_string(),
        "streamable-http",
    );
    let lifecycle_mode = crate::transport::client_lifecycle_mode(
        server_config.handshake_mode(),
        server_config.protocol_version(),
    )
    .map_err(|message| {
        connect_failed(instance_id, name, url, FailureCode::ConfigInvalid, message)
    })?;
    match rmcp::service::serve_client_with_lifecycle(handler, transport, lifecycle_mode).await {
        Ok(client) => Ok(client),
        Err(error) => {
            tracing::warn!(
                target: "mcpstore::transport::http",
                service = name,
                url,
                error = %error,
                "http connect failed"
            );
            // The handshake's own 401 challenge is the authoritative
            // discovery hint for this endpoint; keep it for the OAuth
            // login that usually follows a connect failure here.
            if let Some(challenge) = error.auth_challenge() {
                auth_coordinator
                    .remember_challenge(instance_id, url, challenge)
                    .await;
            }
            Err(crate::transport::handshake_error(
                server_config.handshake_mode(),
                error,
            ))
        }
    }
}
