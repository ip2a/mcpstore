use crate::auth::{AuthCoordinator, AuthStatus};
use crate::config::ServerConfig;
use crate::error::{Error, ErrorContext, FailureCode, Result};
use crate::events::EventBus;
use crate::health::supervisor::InstanceSupervisor;
use crate::identity::InstanceId;
use crate::registry::ServiceRegistry;
use crate::store::{CoreFrameCaptureOptions, CoreStdioStderrOptions};
use crate::telemetry::FrameTelemetry;
use crate::transport::handler::McpStoreClientHandler;
use crate::transport::stdio::StdioProcess;
use crate::transport::{http as http_transport, stdio as stdio_transport};

pub use crate::transport::pool::ConnectionPool;

use rmcp::model::{ClientRequest, PingRequest, ServerPeerInfo};
use rmcp::service::{RoleClient, RunningService};
use std::sync::Arc;

pub(super) type McpClient = RunningService<RoleClient, McpStoreClientHandler>;

fn ping_method_not_found(error: &rmcp::service::ServiceError) -> bool {
    matches!(
        error,
        rmcp::service::ServiceError::McpError(rmcp::model::ErrorData {
            code: rmcp::model::ErrorCode::METHOD_NOT_FOUND,
            ..
        })
    )
}

enum ActiveClient {
    Stdio(McpClient),
    Http(McpClient),
}

pub struct McpConnection {
    instance_id: InstanceId,
    name: String,
    config: ServerConfig,
    /// Per-process-start identity: every stdio spawn allocates a fresh epoch
    /// and re-points the pool entry's generation to it, so an exit report is
    /// attributed to the exact process that produced it — two spawns of one
    /// connection (handshake fallback) never share an identity.
    identity: crate::transport::pool::ConnectionIdentity,
    client: Option<ActiveClient>,
    stdio_process: Option<stdio_transport::StdioProcess>,
    auth_coordinator: AuthCoordinator,
    pub(in crate::transport) handler: McpStoreClientHandler,
    pub(in crate::transport) subscription_task: Option<tokio::task::JoinHandle<()>>,
    event_bus: crate::events::EventBus,
    /// Pool-shared sink cell; resolved at connect time so late attachment
    /// still covers the next connection.
    frame_telemetry: Arc<std::sync::OnceLock<Option<Arc<dyn FrameTelemetry>>>>,
    upstream_frames: CoreFrameCaptureOptions,
    stdio_stderr: CoreStdioStderrOptions,
}

impl McpConnection {
    pub(crate) fn new(
        instance_id: InstanceId,
        name: String,
        config: ServerConfig,
        identity: crate::transport::pool::ConnectionIdentity,
        auth_coordinator: AuthCoordinator,
        registry: ServiceRegistry,
        event_bus: EventBus,
        frame_telemetry: Arc<std::sync::OnceLock<Option<Arc<dyn FrameTelemetry>>>>,
        upstream_frames: CoreFrameCaptureOptions,
        stdio_stderr: CoreStdioStderrOptions,
    ) -> Self {
        Self {
            instance_id,
            name,
            config: config.clone(),
            identity,
            client: None,
            stdio_process: None,
            auth_coordinator,
            handler: McpStoreClientHandler::new(instance_id, registry, event_bus.clone())
                .with_protocol_version(crate::transport::pinned_protocol_version(&config)),
            event_bus,
            subscription_task: None,
            frame_telemetry,
            upstream_frames,
            stdio_stderr,
        }
    }

    fn frame_telemetry(&self) -> Option<Arc<dyn FrameTelemetry>> {
        if !self.upstream_frames.enabled {
            return None;
        }
        self.frame_telemetry.get().and_then(|slot| slot.clone())
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_some()
            && self
                .stdio_process
                .as_ref()
                .map(StdioProcess::is_running)
                .unwrap_or(true)
    }

    /// PID of the stdio service process, `None` for HTTP transports or when
    /// not connected.
    pub(in crate::transport) fn stdio_pid(&self) -> Option<u32> {
        self.stdio_process.as_ref().and_then(StdioProcess::pid)
    }

    #[cfg(test)]
    pub(super) fn from_test_client(
        instance_id: InstanceId,
        client: McpClient,
        handler: McpStoreClientHandler,
    ) -> Self {
        Self {
            instance_id,
            name: "protocol-test".to_string(),
            config: ServerConfig::default(),
            identity: crate::transport::pool::ConnectionIdentity::detached(instance_id, 1),
            client: Some(ActiveClient::Stdio(client)),
            stdio_process: None,
            auth_coordinator: AuthCoordinator::for_tests(
                crate::auth::SystemKeyring::new().expect("test keyring"),
                crate::auth::test_state_manager(),
            )
            .expect("test auth coordinator"),
            handler,
            event_bus: crate::events::EventBus::new(),
            subscription_task: None,
            frame_telemetry: Arc::new(std::sync::OnceLock::new()),
            upstream_frames: crate::store::CoreDiagnosticsOptions::default().upstream_frames,
            stdio_stderr: crate::store::CoreDiagnosticsOptions::default().stdio_stderr,
        }
    }

    /// `generation` is the pool entry this connect runs under: the stdio
    /// exit watcher carries it so a late ProcessExit observation is
    /// currency-gated and cannot misattribute a successor generation.
    pub(crate) async fn connect(
        &mut self,
        supervisor: Option<Arc<InstanceSupervisor>>,
        launches: &crate::transport::LaunchReceipts,
        injection_scope: u64,
        generation: std::sync::Weak<tokio::sync::Mutex<McpConnection>>,
    ) -> Result<()> {
        let mode = self.config.handshake_mode();
        let result = self
            .connect_once(
                supervisor.clone(),
                launches,
                injection_scope,
                generation.clone(),
            )
            .await;
        let error = match result {
            Err(error) if needs_fallback(&error, mode) => error,
            other => return other,
        };
        tracing::warn!(
            service = %self.name,
            from_mode = ?mode,
            code = %error.code(),
            "handshake fallback to initialize"
        );
        self.event_bus
            .publish(
                crate::events::Event::new(
                    crate::events::EventKind::HandshakeFallback.as_str(),
                    serde_json::json!({
                        "instance_id": self.instance_id,
                        "service_name": self.name,
                        "from_mode": mode.as_str(),
                        "code": error.code().as_str(),
                    }),
                ),
                true,
            )
            .await;
        // At most one fallback per connect: the second attempt runs with the
        // override below and its failure is returned as-is.
        self.config
            .mcpstore
            .get_or_insert_with(Default::default)
            .handshake_mode = Some(crate::config::HandshakeMode::Initialize);
        self.connect_once(supervisor, launches, injection_scope, generation)
            .await
    }

    async fn connect_once(
        &mut self,
        supervisor: Option<Arc<InstanceSupervisor>>,
        launches: &crate::transport::LaunchReceipts,
        injection_scope: u64,
        generation: std::sync::Weak<tokio::sync::Mutex<McpConnection>>,
    ) -> Result<()> {
        let transport_type = self.config.infer_transport().to_owned();
        tracing::info!(
            "Connecting to service {} (transport={})",
            self.name,
            transport_type
        );

        let result = match transport_type.as_str() {
            "stdio" => {
                self.connect_stdio(supervisor, launches, injection_scope, generation)
                    .await
            }
            "streamable-http" | "http" => self.connect_http().await,
            other => Err(Error::new(
                FailureCode::ConnectionUnsupported,
                format!("Unsupported transport type: {other}"),
            )),
        };
        if let Err(error) = &result {
            // Auth outcomes are a normal login flow, not a connection failure,
            // so they stay out. Everything else logs code + detail: some
            // failures never reach a transport-level log line (e.g. a child
            // process dying before handshake), and this is the breadcrumb.
            if error.code() != crate::error::FailureCode::ConnectionAuthRequired {
                tracing::warn!(
                    service = %self.name,
                    transport = transport_type,
                    instance_id = %self.instance_id,
                    code = %error.code(),
                    error = %error,
                    "connect failed"
                );
            }
        }
        result
    }

    async fn connect_stdio(
        &mut self,
        supervisor: Option<Arc<InstanceSupervisor>>,
        launches: &crate::transport::LaunchReceipts,
        injection_scope: u64,
        generation: std::sync::Weak<tokio::sync::Mutex<McpConnection>>,
    ) -> Result<()> {
        // A fresh identity per real process start: the fallback attempt is a
        // different process than the failed one, and only the CURRENT
        // process's exit may ever influence this entry.
        let connection_epoch = self.identity.begin_process();
        let (client, process) = stdio_transport::connect(
            injection_scope,
            &self.name,
            &self.config,
            self.handler.clone(),
            self.instance_id,
            connection_epoch,
            supervisor,
            generation,
            self.frame_telemetry(),
            self.upstream_frames.capture_payload,
            self.stdio_stderr.clone(),
            launches,
        )
        .await?;
        tracing::info!("stdio connected: {}", self.name);
        self.client = Some(ActiveClient::Stdio(client));
        self.stdio_process = Some(process);
        Ok(())
    }

    async fn connect_http(&mut self) -> Result<()> {
        let client = http_transport::connect(
            self.instance_id,
            &self.name,
            &self.config,
            &self.auth_coordinator,
            self.handler.clone(),
            self.frame_telemetry(),
            self.upstream_frames.capture_payload,
        )
        .await?;
        tracing::info!("HTTP connected: {}", self.name);
        self.client = Some(ActiveClient::Http(client));
        Ok(())
    }

    pub async fn disconnect(&mut self) -> Result<()> {
        if let Some(task) = self.subscription_task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(process) = self.stdio_process.take() {
            process.shutdown().await;
        }
        if let Some(client) = self.client.take() {
            let inner = match client {
                ActiveClient::Stdio(c) => c,
                ActiveClient::Http(c) => c,
            };
            inner.cancel().await.ok();
            self.handler.shutdown().await;
            tracing::info!("[TRANSPORT] Disconnected: {}", self.name);
        }
        Ok(())
    }

    pub(in crate::transport) fn instance_id(&self) -> InstanceId {
        self.instance_id
    }

    /// The service name every message of this connection is labelled with.
    pub(in crate::transport) fn name(&self) -> &str {
        &self.name
    }

    pub(in crate::transport) fn open_elicitation_session(
        &self,
        options: crate::transport::McpElicitationSessionOptions,
    ) -> Result<crate::transport::McpElicitationSession> {
        self.handler
            .open_elicitation_session(options)
            .map_err(|()| {
                Error::new(
                    FailureCode::ElicitationInvalidResponse,
                    format!(
                        "an elicitation session is already active for service instance {}",
                        self.instance_id
                    ),
                )
                .with_context(ErrorContext::Service {
                    instance_id: self.instance_id,
                    service_name: self.name.clone(),
                })
            })
    }

    pub(in crate::transport) fn subscribe_progress(
        &self,
    ) -> tokio::sync::broadcast::Receiver<rmcp::model::ProgressNotificationParam> {
        self.handler.subscribe_progress()
    }

    /// The resource URL a `WWW-Authenticate` challenge is keyed by.
    pub(in crate::transport) fn resource_url(&self) -> Option<&str> {
        self.config.url.as_deref()
    }

    pub(in crate::transport) fn execution_auth(
        &self,
    ) -> (AuthCoordinator, crate::auth::AuthConfig) {
        (self.auth_coordinator.clone(), self.config.auth.clone())
    }

    pub(in crate::transport) fn peer_info(&self) -> Result<Arc<ServerPeerInfo>> {
        self.get_client()?.peer_info().ok_or_else(|| {
            Error::new(
                FailureCode::HandshakeFailed,
                format!("MCP handshake metadata unavailable for {}", self.name),
            )
        })
    }

    pub async fn ping(&self, timeout: std::time::Duration) -> Result<()> {
        let client = self.get_client()?;
        let result = tokio::time::timeout(
            timeout,
            client.send_request(ClientRequest::PingRequest(PingRequest::default())),
        )
        .await
        .map_err(|_| {
            Error::new(
                FailureCode::CallTimedOut,
                format!("MCP request timed out after {timeout:?}"),
            )
        })?;
        match result {
            Ok(_) => Ok(()),
            // A correlated JSON-RPC error proves the transport and server are
            // alive. Some deployed servers do not implement optional ping.
            Err(error) if ping_method_not_found(&error) => Ok(()),
            Err(error) => Err(Error::new(
                FailureCode::ToolFailed,
                format!("MCP ping failed: {error}"),
            )),
        }
    }

    pub(in crate::transport) fn get_client(&self) -> Result<&McpClient> {
        match &self.client {
            Some(ActiveClient::Stdio(c)) => Ok(c),
            Some(ActiveClient::Http(c)) => Ok(c),
            None => Err(Error::new(
                FailureCode::NotConnected,
                format!("Not connected: {}", self.name),
            )),
        }
    }

    pub(in crate::transport) async fn classify_client_failure(&self, fallback: Error) -> Error {
        if self.config.auth.is_none() {
            return fallback;
        }
        match self.auth_coordinator.status(self.instance_id).await {
            AuthStatus::Unauthenticated => crate::transport::auth_required_error(
                &self.name,
                self.auth_coordinator
                    .auth_required(self.instance_id, &self.config.auth),
            ),
            AuthStatus::ScopeUpgradeRequired => {
                let required_scope = self.auth_coordinator.required_scope(self.instance_id).await;
                crate::transport::insufficient_scope_error(
                    &self.name,
                    self.instance_id,
                    required_scope,
                )
            }
            _ => fallback,
        }
    }
}

fn needs_fallback(error: &Error, mode: crate::config::HandshakeMode) -> bool {
    // The policy table is the single source of which codes are fallback-eligible;
    // do not re-list handshake codes here or the two lists can drift apart.
    matches!(
        error.code().policy(),
        crate::error::RecoveryPolicy::HandshakeFallback
    ) && matches!(
        mode,
        crate::config::HandshakeMode::Auto | crate::config::HandshakeMode::Discover
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::test_support::{DiscoverReply, RawHandshakeServer};

    #[test]
    fn ping_method_not_found_means_server_responded() {
        let error = rmcp::service::ServiceError::McpError(rmcp::model::ErrorData::new(
            rmcp::model::ErrorCode::METHOD_NOT_FOUND,
            "method not found: ping",
            None,
        ));
        assert!(ping_method_not_found(&error));
    }
    use crate::events::EventBus;
    use crate::identity::{ScopeRef, ServiceInstanceKey};
    use crate::registry::ServiceRegistry;

    #[test]
    fn fallback_is_eligible_only_for_handshake_codes_in_probe_modes() {
        use crate::config::HandshakeMode;
        let code = |code| Error::new(code, "handshake");
        for error in [
            code(FailureCode::HandshakeIncompatible),
            code(FailureCode::HandshakeRejected),
            code(FailureCode::HandshakeUncorrelated),
        ] {
            assert!(needs_fallback(&error, HandshakeMode::Auto));
            assert!(needs_fallback(&error, HandshakeMode::Discover));
            assert!(!needs_fallback(&error, HandshakeMode::Initialize));
        }
        assert!(!needs_fallback(
            &Error::new(FailureCode::HandshakeFailed, "handshake"),
            HandshakeMode::Auto
        ));
        assert!(!needs_fallback(
            &Error::new(FailureCode::ConnectionRefused, "refused"),
            HandshakeMode::Auto
        ));
    }

    #[tokio::test]
    async fn sse_transport_is_rejected_before_connecting() {
        let instance_id = ServiceInstanceKey::new("sse-service", ScopeRef::Store).instance_id();
        let config = ServerConfig {
            url: Some("http://127.0.0.1:9/sse".to_string()),
            transport: Some("sse".to_string()),
            ..ServerConfig::default()
        };
        let mut connection = McpConnection::new(
            instance_id,
            "sse-service".to_string(),
            config,
            crate::transport::pool::ConnectionIdentity::detached(instance_id, 1),
            AuthCoordinator::for_tests(
                crate::auth::SystemKeyring::new().expect("test keyring"),
                crate::auth::test_state_manager(),
            )
            .expect("test auth coordinator"),
            ServiceRegistry::new(),
            EventBus::new(),
            Arc::new(std::sync::OnceLock::new()),
            crate::store::CoreDiagnosticsOptions::default().upstream_frames,
            crate::store::CoreDiagnosticsOptions::default().stdio_stderr,
        );

        let error = connection
            .connect(
                None,
                &crate::transport::LaunchReceipts::new(),
                4242,
                std::sync::Weak::new(),
            )
            .await
            .unwrap_err();

        assert_eq!(error.code(), FailureCode::ConnectionUnsupported);
        assert_eq!(error.message(), "Unsupported transport type: sse");
        assert!(!connection.is_connected());
    }

    fn fallback_test_connection(url: String, mode: crate::config::HandshakeMode) -> McpConnection {
        let instance_id =
            ServiceInstanceKey::new("fallback-service", ScopeRef::Store).instance_id();
        let config = ServerConfig {
            url: Some(url),
            transport: Some("http".to_string()),
            mcpstore: Some(crate::config::McpStoreExtension {
                handshake_mode: Some(mode),
                ..Default::default()
            }),
            ..ServerConfig::default()
        };
        McpConnection::new(
            instance_id,
            "fallback-service".to_string(),
            config,
            crate::transport::pool::ConnectionIdentity::detached(instance_id, 1),
            AuthCoordinator::for_tests(
                crate::auth::SystemKeyring::new().expect("test keyring"),
                crate::auth::test_state_manager(),
            )
            .expect("test auth coordinator"),
            ServiceRegistry::new(),
            EventBus::new(),
            Arc::new(std::sync::OnceLock::new()),
            crate::store::CoreDiagnosticsOptions::default().upstream_frames,
            crate::store::CoreDiagnosticsOptions::default().stdio_stderr,
        )
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn fallback_case(
        reply: DiscoverReply,
        mode: crate::config::HandshakeMode,
    ) -> (crate::error::Result<()>, usize, usize) {
        let discover_count = Arc::new(AtomicUsize::new(0));
        let initialize_count = Arc::new(AtomicUsize::new(0));
        let server = RawHandshakeServer {
            discover_reply: reply,
            reject_initialize: false,
            discover_count: discover_count.clone(),
            initialize_count: initialize_count.clone(),
        };
        let url = server.spawn().await;
        let mut connection = fallback_test_connection(url, mode);
        let result = connection
            .connect(
                None,
                &crate::transport::LaunchReceipts::new(),
                4242,
                std::sync::Weak::new(),
            )
            .await;
        // Give the fixture a beat to finish counting the last request.
        for _ in 0..50 {
            let served =
                discover_count.load(Ordering::SeqCst) + initialize_count.load(Ordering::SeqCst);
            if served >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        (
            result,
            discover_count.load(Ordering::SeqCst),
            initialize_count.load(Ordering::SeqCst),
        )
    }

    #[tokio::test]
    async fn discover_rejected_with_method_not_found_falls_back_exactly_once() {
        let (result, discover, initialize) = fallback_case(
            DiscoverReply::RpcError(-32601),
            crate::config::HandshakeMode::Discover,
        )
        .await;
        result.expect("fallback to initialize connects");
        assert_eq!(discover, 1, "exactly one discover probe");
        assert_eq!(initialize, 1, "exactly one initialize after fallback");
    }

    #[tokio::test]
    async fn discover_rejected_with_invalid_params_falls_back_exactly_once() {
        let (result, discover, initialize) = fallback_case(
            DiscoverReply::RpcError(-32602),
            crate::config::HandshakeMode::Auto,
        )
        .await;
        result.expect("fallback to initialize connects");
        assert_eq!(discover, 1);
        assert_eq!(initialize, 1);
    }

    #[tokio::test]
    async fn uncorrelated_discover_response_falls_back_exactly_once() {
        let (result, discover, initialize) = fallback_case(
            DiscoverReply::MismatchedId,
            crate::config::HandshakeMode::Auto,
        )
        .await;
        result.expect("fallback to initialize connects");
        assert_eq!(discover, 1);
        assert_eq!(initialize, 1);
    }

    #[tokio::test]
    async fn initialize_mode_never_falls_back() {
        let initialize_count = Arc::new(AtomicUsize::new(0));
        let server = RawHandshakeServer {
            discover_reply: DiscoverReply::RpcError(-32601),
            reject_initialize: true,
            discover_count: Arc::new(AtomicUsize::new(0)),
            initialize_count: initialize_count.clone(),
        };
        let url = server.spawn().await;
        let mut connection =
            fallback_test_connection(url, crate::config::HandshakeMode::Initialize);
        let error = connection
            .connect(
                None,
                &crate::transport::LaunchReceipts::new(),
                4242,
                std::sync::Weak::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), FailureCode::HandshakeIncompatible);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(initialize_count.load(Ordering::SeqCst), 1, "no retry");
    }
}
