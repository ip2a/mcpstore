//! Transport layer: connections to MCP services (stdio and streamable-http).
//!
//! Logging conventions: subscriber output shows tracing targets, so never
//! hand-write prefixes like `[TRANSPORT]` in messages — filter by target
//! (e.g. `RUST_LOG=mcpstore::transport::http=debug`) instead. New logs on
//! connection paths carry `service` / `instance_id` fields so failures are
//! greppable.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub mod client;
mod content;
mod elicitation;
mod execution;
mod handler;
mod http;
mod oauth;
mod observed_http;
mod pool;
mod prompts;
mod protocol;
mod resources;
mod stdio;
mod task_state;
mod tasks;
#[cfg(test)]
pub(crate) mod test_support;
mod telemetry_transport;
mod tools;

pub use pool::ConnectionPool;
#[cfg(test)]
pub(crate) use pool::ConnectionIdentity;
pub use stdio::{LaunchOutcome, LaunchReceipts};
#[cfg(test)]
#[cfg(test)]
pub(crate) use stdio::arm_monitor_fault;

pub(crate) use elicitation::McpElicitationController;
pub use elicitation::{
    validate_form_response, validate_handoff_url, McpElicitationRequest, McpElicitationRequestKind,
    McpElicitationResponseError, McpElicitationSession, McpElicitationSessionOptions,
};
pub use execution::{
    McpExecutionOptions, McpExecutionProgress, McpExecutionUpdate, McpToolExecutionHandle,
};
#[cfg(test)]
pub(crate) use oauth::McpStoreOAuthClient;
#[cfg(test)]
pub(crate) use observed_http::ObservedHttpClient;
pub use protocol::{
    McpCompletion, McpCompletionReference, McpCompletionRequest, McpServerCapabilities,
    McpServerImplementation, McpServerMetadata,
};
pub use task_state::McpTaskRecord;
pub(crate) use task_state::TaskStateStore;
pub use tasks::{McpTask, McpTaskStatus, McpToolExecution};

use crate::config::HandshakeMode;

/// Maps a configured [`HandshakeMode`] plus an optional pinned protocol
/// version to the rmcp lifecycle mode used at the transport layer. Only
/// `discover`/`initialize`/`auto` are produced here; no fallback is applied —
/// the selected mode wins and a failure is surfaced as a normal connection
/// error. A pinned version replaces rmcp's hard-coded `2026-07-28`
/// preference everywhere; pinning a version without the legacy `initialize`
/// handshake (`2026-07-28`) together with the Initialize mode is a config
/// error because that handshake does not exist in that protocol revision.
pub(crate) fn client_lifecycle_mode(
    mode: HandshakeMode,
    protocol_version: Option<&crate::config::ProtocolVersionPin>,
) -> Result<rmcp::service::ClientLifecycleMode, String> {
    use rmcp::model::ProtocolVersion;
    // rmcp keeps the version string private; deserialize through its serde
    // impl (values are already validated by the config layer).
    let parse = |pin: &crate::config::ProtocolVersionPin| -> ProtocolVersion {
        serde_json::from_str::<ProtocolVersion>(&format!("\"{}\"", pin.as_str()))
            .expect("config-validated protocol version must deserialize")
    };
    let pinned = protocol_version
        .map(parse)
        .unwrap_or(ProtocolVersion::V_2026_07_28);
    let preferred_versions = vec![pinned];
    match mode {
        HandshakeMode::Auto => {
            let legacy_version = protocol_version
                .filter(|pin| pin.has_initialize())
                .map(parse);
            Ok(rmcp::service::ClientLifecycleMode::Auto {
                preferred_versions,
                legacy_version,
            })
        }
        HandshakeMode::Discover => {
            Ok(rmcp::service::ClientLifecycleMode::Discover { preferred_versions })
        }
        HandshakeMode::Initialize => {
            if let Some(pin) = protocol_version {
                if !pin.has_initialize() {
                    return Err(format!(
                        "protocol_version {} has no initialize handshake; use handshake_mode auto or discover",
                        pin.as_str()
                    ));
                }
            }
            Ok(rmcp::service::ClientLifecycleMode::Initialize)
        }
    }
}

/// Parses the configured [`ProtocolVersionPin`] into an rmcp version. Config
/// deserialization already rejected unknown versions, so this only converts.
pub(crate) fn pinned_protocol_version(
    server_config: &crate::config::ServerConfig,
) -> Option<rmcp::model::ProtocolVersion> {
    let pin = server_config.protocol_version()?;
    serde_json::from_str::<rmcp::model::ProtocolVersion>(&format!("\"{}\"", pin.as_str())).ok()
}

/// Whether the handshake failure itself proves the peer answered with a
/// response-shaped message. After a failed handshake this connect closes the
/// child's stdin, so an exit observed during the error handling is the
/// teardown, not a startup crash — the "exited during startup" detail must
/// only be claimed when the raw error is transport-shaped (no response ever
/// arrived). A JSON-RPC error reply (`JsonRpcError` — a plain `-32601` from
/// a non-MCP server, for example) is itself a response: it proves the peer
/// spoke the protocol, so the real rejection leads and any exit is a
/// secondary fact.
pub(crate) fn handshake_peer_responded(error: &rmcp::service::ClientInitializeError) -> bool {
    use rmcp::service::ClientInitializeError;
    match error {
        ClientInitializeError::ExpectedInitResult(_)
        | ClientInitializeError::ExpectedInitResponse(_)
        | ClientInitializeError::ConflictInitResponseId(..)
        | ClientInitializeError::UncorrelatedErrorResponse { .. }
        | ClientInitializeError::NoCompatibleProtocolVersion { .. }
        | ClientInitializeError::JsonRpcError(_) => true,
        // Either phase answering proves the exchange happened: a discover
        // rejection followed by a fallback-phase close is still a peer that
        // spoke the protocol, never a startup crash.
        ClientInitializeError::LegacyFallbackFailed { discover, fallback } => {
            handshake_peer_responded(discover) || handshake_peer_responded(fallback)
        }
        _ => false,
    }
}

/// Classifies a rmcp handshake failure into the unified error value.
/// Structured rmcp variants map directly (no string matching); the ids and
/// JSON-RPC code ride along in `ErrorContext::Handshake` for logs and the
/// fallback executor.
pub(crate) fn handshake_error(
    mode: crate::config::HandshakeMode,
    error: rmcp::service::ClientInitializeError,
) -> crate::error::Error {
    use crate::error::{Error, ErrorContext, FailureCode};
    use rmcp::model::ErrorCode;
    use rmcp::service::ClientInitializeError;

    let (code, rpc_code, expected_id, received_id): (
        FailureCode,
        Option<i32>,
        Option<String>,
        Option<String>,
    ) = match &error {
        _ if error.is_authorization_required()
            && error.auth_challenge().is_some_and(|challenge| {
                challenge
                    .split_ascii_whitespace()
                    .next()
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("Bearer"))
            }) =>
        {
            (FailureCode::ConnectionAuthRequired, None, None, None)
        }
        ClientInitializeError::UncorrelatedErrorResponse { expected, received } => (
            FailureCode::HandshakeUncorrelated,
            None,
            Some(expected.to_string()),
            Some(received.to_string()),
        ),
        ClientInitializeError::ConflictInitResponseId(expected, received) => (
            FailureCode::HandshakeUncorrelated,
            None,
            Some(expected.to_string()),
            Some(received.to_string()),
        ),
        ClientInitializeError::JsonRpcError(data) => {
            let rpc = data.code.0;
            let code = if rpc == ErrorCode::METHOD_NOT_FOUND.0 {
                FailureCode::HandshakeIncompatible
            } else if rpc == ErrorCode::INVALID_REQUEST.0 || rpc == ErrorCode::INVALID_PARAMS.0 {
                FailureCode::HandshakeRejected
            } else {
                FailureCode::HandshakeFailed
            };
            (code, Some(rpc), None, None)
        }
        // Version negotiation failed against a discover-only offer set: a
        // legacy initialize handshake may still succeed.
        ClientInitializeError::NoCompatibleProtocolVersion { .. } => {
            (FailureCode::HandshakeIncompatible, None, None, None)
        }
        // rmcp's Auto already exhausted discover→initialize internally;
        // re-falling back would be a third attempt, so classify as a
        // generic handshake failure (Retry policy, not fallback). Both
        // phase reasons and the first available JSON-RPC code ride along:
        // a peer that answered the discover probe is not a blank failure.
        ClientInitializeError::LegacyFallbackFailed { discover, fallback } => {
            let phase_rpc = |phase: &rmcp::service::ClientInitializeError| match phase {
                rmcp::service::ClientInitializeError::JsonRpcError(data) => Some(data.code.0),
                _ => None,
            };
            let rpc_code = phase_rpc(discover)
                .or_else(|| phase_rpc(fallback))
                .map(i64::from);
            return Error::new(
                    FailureCode::HandshakeFailed,
                    format!("handshake failed after fallback (discover: {discover}; initialize: {fallback})"),
                )
                .with_context(ErrorContext::Handshake {
                    mode,
                    rpc_code,
                    expected_id: None,
                    received_id: None,
                })
                .with_source(error);
        }
        ClientInitializeError::ConnectionClosed(_) | ClientInitializeError::Cancelled => {
            (FailureCode::ConnectionClosed, None, None, None)
        }
        ClientInitializeError::TransportError { .. } => {
            (FailureCode::ConnectionRefused, None, None, None)
        }
        ClientInitializeError::ExpectedInitResponse(_)
        | ClientInitializeError::ExpectedInitResult(_)
        | ClientInitializeError::NoPreferredProtocolVersion => {
            (FailureCode::HandshakeFailed, None, None, None)
        }
        #[allow(unreachable_patterns)]
        _ => (FailureCode::HandshakeFailed, None, None, None),
    };
    Error::new(code, format!("MCP handshake failed: {error}"))
        .with_context(ErrorContext::Handshake {
            mode,
            rpc_code: rpc_code.map(i64::from),
            expected_id,
            received_id,
        })
        .with_source(error)
}

/// The login failure of a connect or a call, named after the service.
pub(crate) fn auth_required_error(
    service_name: &str,
    required: crate::auth::AuthRequired,
) -> crate::error::Error {
    crate::error::Error::new(
        crate::error::FailureCode::ConnectionAuthRequired,
        format!("service {service_name}: {required}"),
    )
    .with_context(crate::error::ErrorContext::Auth { required })
}

/// Same for a call the server refused for a missing scope.
pub(crate) fn insufficient_scope_error(
    service_name: &str,
    instance_id: crate::identity::InstanceId,
    required_scope: Option<String>,
) -> crate::error::Error {
    crate::error::Error::new(
        crate::error::FailureCode::ConnectionScope,
        format!(
            "insufficient OAuth scope for service {service_name}, required: {required_scope:?}"
        ),
    )
    .with_context(crate::error::ErrorContext::Scope {
        instance_id,
        required_scope,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredTool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub description: String,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icons: Option<Value>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

impl From<rmcp::model::Tool> for DiscoveredTool {
    fn from(tool: rmcp::model::Tool) -> Self {
        Self {
            name: tool.name.to_string(),
            title: tool.title,
            description: tool.description.unwrap_or_default().to_string(),
            input_schema: serde_json::to_value(&tool.input_schema).unwrap_or_default(),
            output_schema: tool
                .output_schema
                .as_ref()
                .and_then(|schema| serde_json::to_value(schema).ok()),
            annotations: tool
                .annotations
                .as_ref()
                .and_then(|annotations| serde_json::to_value(annotations).ok()),
            icons: tool
                .icons
                .as_ref()
                .and_then(|icons| serde_json::to_value(icons).ok()),
            meta: tool
                .meta
                .as_ref()
                .and_then(|meta| serde_json::to_value(meta).ok()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredResource {
    pub uri: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icons: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredResourceTemplate {
    pub uri_template: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icons: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredPrompt {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icons: Option<Value>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCallResult {
    pub content: Vec<ContentItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    pub is_error: bool,
    /// Protocol-level result metadata (`_meta`), passed through untouched —
    /// a lazy sign-in refusal rides in `mcp/www_authenticate`.
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type")]
pub enum ContentItem {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<serde_json::Value>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<serde_json::Value>,
    },
    #[serde(rename = "image")]
    Image {
        data: String,
        mime_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<serde_json::Value>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<serde_json::Value>,
    },
    #[serde(rename = "audio")]
    Audio {
        data: String,
        mime_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<serde_json::Value>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<serde_json::Value>,
    },
    #[serde(rename = "resource")]
    Resource {
        resource: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<serde_json::Value>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<serde_json::Value>,
    },
    #[serde(rename = "resource_link")]
    ResourceLink {
        resource: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        annotations: Option<serde_json::Value>,
    },
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use crate::config::{HandshakeMode, ProtocolVersionPin, ServerConfig};
    use rmcp::service::ClientLifecycleMode;
    use serde_json::json;

    fn pin(version: &str) -> ProtocolVersionPin {
        serde_json::from_value(json!(version)).unwrap()
    }

    #[test]
    fn pinned_version_drives_auto_and_discover_modes() {
        let pinned = pin("2025-11-25");
        let parse =
            |v: &str| serde_json::from_value::<rmcp::model::ProtocolVersion>(json!(v)).unwrap();
        match client_lifecycle_mode(HandshakeMode::Auto, Some(&pinned)).unwrap() {
            ClientLifecycleMode::Auto {
                preferred_versions,
                legacy_version,
            } => {
                assert_eq!(preferred_versions, vec![parse("2025-11-25")]);
                assert_eq!(legacy_version, Some(parse("2025-11-25")));
            }
            other => panic!("unexpected lifecycle mode {other:?}"),
        }
        match client_lifecycle_mode(HandshakeMode::Discover, Some(&pinned)).unwrap() {
            ClientLifecycleMode::Discover { preferred_versions } => {
                assert_eq!(preferred_versions, vec![parse("2025-11-25")]);
            }
            other => panic!("unexpected lifecycle mode {other:?}"),
        }
    }

    #[test]
    fn discover_only_version_rejects_initialize_mode() {
        let pinned = pin("2026-07-28");
        let error = client_lifecycle_mode(HandshakeMode::Initialize, Some(&pinned)).unwrap_err();
        assert!(error.contains("no initialize handshake"), "{error}");
        match client_lifecycle_mode(HandshakeMode::Auto, Some(&pinned)).unwrap() {
            ClientLifecycleMode::Auto { legacy_version, .. } => assert!(legacy_version.is_none()),
            other => panic!("unexpected lifecycle mode {other:?}"),
        }
        assert!(client_lifecycle_mode(HandshakeMode::Initialize, None).is_ok());
    }

    #[test]
    fn handler_protocol_version_matches_config_pin() {
        let config: ServerConfig = serde_json::from_value(json!({
            "url": "http://localhost:8080/mcp",
            "_mcpstore": {"scopes": {}, "protocol_version": "2025-03-26"}
        }))
        .unwrap();
        assert_eq!(
            pinned_protocol_version(&config),
            serde_json::from_value(json!("2025-03-26")).ok()
        );
        let unpinned: ServerConfig =
            serde_json::from_value(json!({"url": "http://localhost:8080/mcp"})).unwrap();
        assert!(pinned_protocol_version(&unpinned).is_none());
    }

    #[test]
    fn auth_failures_name_the_service() {
        use crate::auth::{AuthFlow, AuthRequired};
        use crate::error::{ErrorContext, FailureCode};
        use crate::identity::{ScopeRef, ServiceInstanceKey};

        let instance_id = ServiceInstanceKey::new("github", ScopeRef::Store).instance_id();
        let required = AuthRequired {
            instance_id,
            flow: AuthFlow::ClientCredentials,
            scopes: vec!["mcp:tools".to_string()],
        };
        let error = auth_required_error("github", required.clone());
        assert_eq!(error.code(), FailureCode::ConnectionAuthRequired);
        assert_eq!(
            error.message(),
            "service github: requires authentication (flow: client_credentials; scopes: mcp:tools)"
        );
        assert_eq!(error.context(), &ErrorContext::Auth { required });

        let error = insufficient_scope_error("github", instance_id, Some("mcp:admin".to_string()));
        assert_eq!(error.code(), FailureCode::ConnectionScope);
        assert_eq!(
            error.message(),
            "insufficient OAuth scope for service github, required: Some(\"mcp:admin\")"
        );
    }
}
