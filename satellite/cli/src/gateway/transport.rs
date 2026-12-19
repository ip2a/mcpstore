use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use std::collections::HashMap;

use super::catalog::{apply_service_routes, apply_tool_routes, service_route_map, tool_route_map};
use super::fs_catalog::{fs_binding_guard, fs_catalog_path, fs_catalog_route};
use super::tools::{read_required_instance_id, read_required_string};
use super::*;
use mcpstore::telemetry::FrameTelemetry;

/// Read the daemon's current service states without changing them. Gateway
/// startup is a read-only projection: disconnected instances are reported Down
/// and their cached payloads are excluded, never connected as a side effect.
pub(super) async fn read_target_instances(
    store: &MCPStore,
    scope: &ScopeRef,
    target_instance_id: Option<InstanceId>,
) -> Result<HashMap<InstanceId, DownService>, BoxErr> {
    let instances = store.list_scope_instances(scope).await?;
    let selected: Vec<mcpstore::ServiceInstance> = if let Some(instance_id) = target_instance_id {
        let matched = instances
            .iter()
            .find(|instance| instance.instance_id == instance_id)
            .ok_or_else(|| format!("Instance {instance_id} is not declared in scope {scope:?}"))?;
        vec![matched.clone()]
    } else {
        instances
    };

    let mut states = FuturesUnordered::new();
    for instance in selected {
        if !store.panel_executes_locally(instance.instance_id).await? {
            continue;
        }
        states.push(async move {
            let state = store.service_state_entry(instance.instance_id).await;
            (instance, state)
        });
    }
    let mut down = HashMap::new();
    while let Some((instance, state)) = states.next().await {
        let state = state?;
        if state.phase == mcpstore::RuntimePhase::Running {
            continue;
        }
        let reason = state
            .failure
            .map(|failure| failure.message)
            .or(state.readiness.message)
            .unwrap_or_else(|| format!("service is not running (phase: {:?})", state.phase));
        down.insert(
            instance.instance_id,
            DownService {
                service_name: instance.service_name,
                reason,
            },
        );
    }
    Ok(down)
}

/// A service that failed to connect at mount build; kept keyed by instance
/// so binding rebuilds can exclude its payloads without re-probing.
#[derive(Clone, Debug)]
pub(super) struct DownService {
    pub(super) service_name: String,
    pub(super) reason: String,
}

impl DownService {
    pub(super) fn issue(&self) -> ProjectionIssue {
        ProjectionIssue::Down {
            service: self.service_name.clone(),
            reason: self.reason.clone(),
        }
    }
}

pub(super) async fn build_tool_bindings(
    store: &MCPStore,
    scope: &ScopeRef,
    target_instance_id: Option<InstanceId>,
    session_key: Option<&str>,
) -> Result<(HashMap<String, ToolBinding>, Vec<ProjectionIssue>), BoxErr> {
    let down = read_target_instances(store, scope, target_instance_id).await?;
    let tool_payloads = if let Some(session_key) = session_key {
        serde_json::to_value(store.list_tools_in_session(session_key).await?)
            .and_then(serde_json::from_value::<Vec<Value>>)
            .map_err(|error| format!("session tool metadata serialization failed: {error}"))?
    } else if let Some(instance_id) = target_instance_id {
        store
            .list_tools_for_instance_with_filter(
                instance_id,
                mcpstore::ToolVisibilityFilter::Available,
            )
            .await?
    } else {
        store.list_tools_scoped(scope).await?
    };
    let overrides_by_instance = service_route_map(store).await?;
    let tool_payloads = apply_service_routes(tool_payloads, &overrides_by_instance)?;
    let tool_payloads = apply_tool_routes(tool_payloads, &tool_route_map(store).await?);

    let (parsed, issues) = classify_tool_payloads(&tool_payloads, &down);

    // Exposed name is the projected `name` (display_name or original). Gateway
    // allows same names: candidates share one list entry; call picks by weight.
    let mut bindings: HashMap<String, ToolBinding> = HashMap::with_capacity(parsed.len());
    for (payload, exposed_name, canonical_tool_name, instance_id, service_name, schema) in parsed {
        let weight = payload
            .get("weight")
            .and_then(Value::as_i64)
            .map(|value| value as i32)
            .unwrap_or(0);
        let description = payload
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);
        let schema = schema.unwrap_or_else(|| {
            let mut fallback = Map::new();
            fallback.insert("type".into(), Value::String("object".into()));
            fallback.insert("properties".into(), Value::Object(Map::new()));
            fallback
        });

        let record_service_name = payload
            .get("real_service_name")
            .and_then(Value::as_str)
            .unwrap_or(&service_name)
            .to_string();
        let candidate = ToolRouteCandidate {
            instance_id,
            tool_name: canonical_tool_name.clone(),
            service_name: record_service_name,
            display_service_name: service_name,
            namespace_applied: false,
            name_mapped: exposed_name != canonical_tool_name,
            weight,
        };

        if let Some(existing) = bindings.get_mut(&exposed_name) {
            existing.candidates.push(candidate);
            // Keep list metadata from the highest-weight candidate (stable on
            // ties: first max wins for the Tool schema shown in tools/list).
            let max_weight = existing
                .candidates
                .iter()
                .map(|route| route.weight)
                .max()
                .unwrap_or(0);
            if weight == max_weight
                && existing
                    .candidates
                    .iter()
                    .filter(|route| route.weight == max_weight)
                    .count()
                    == 1
            {
                let mut tool = Tool::new_with_raw(
                    exposed_name.clone(),
                    description.clone().map(Into::into),
                    Arc::new(schema),
                );
                tool.title = payload
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                tool.icons = payload
                    .get("icons")
                    .cloned()
                    .and_then(|value| serde_json::from_value(value).ok());
                tool.annotations = payload
                    .get("annotations")
                    .cloned()
                    .and_then(|value| serde_json::from_value(value).ok());
                tool.meta = payload
                    .get("_meta")
                    .cloned()
                    .and_then(|value| serde_json::from_value(value).ok());
                existing.tool = tool;
            }
            continue;
        }

        let mut tool = Tool::new_with_raw(
            exposed_name.clone(),
            description.clone().map(Into::into),
            Arc::new(schema),
        );
        tool.title = payload
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_string);
        tool.icons = payload
            .get("icons")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        tool.annotations = payload
            .get("annotations")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        tool.meta = payload
            .get("_meta")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok());
        bindings.insert(
            exposed_name,
            ToolBinding {
                tool,
                candidates: vec![candidate],
            },
        );
    }

    Ok((bindings, issues))
}

/// Upstream payload → binding input, with failure isolation. A malformed
/// payload skips its own tool, a down service skips its whole payload set,
/// and a missing/invalid `input_schema` marks the tool degraded (exposed
/// with an empty-object fallback by the caller). The mount and every
/// healthy tool keep working; defects go to the projection report — never
/// as a broken tool list.
#[allow(clippy::type_complexity)]
pub(super) fn classify_tool_payloads<'a>(
    tool_payloads: &'a [Value],
    down: &HashMap<InstanceId, DownService>,
) -> (
    Vec<(
        &'a Value,
        String,
        String,
        InstanceId,
        String,
        Option<Map<String, Value>>,
    )>,
    Vec<ProjectionIssue>,
) {
    let mut issues: Vec<ProjectionIssue> = down.values().map(DownService::issue).collect();
    let mut parsed = Vec::with_capacity(tool_payloads.len());
    for payload in tool_payloads {
        let service_hint = payload
            .get("service_name")
            .and_then(Value::as_str)
            .map(str::to_string);
        let original_name = match read_required_string(payload, "name") {
            Ok(name) => name,
            Err(error) => {
                issues.push(ProjectionIssue::SkippedTool {
                    service: service_hint.clone(),
                    tool: None,
                    reason: error.to_string(),
                });
                continue;
            }
        };
        let canonical_tool_name = match read_required_string(payload, "tool_name") {
            Ok(name) => name,
            Err(error) => {
                issues.push(ProjectionIssue::SkippedTool {
                    service: service_hint.clone(),
                    tool: Some(original_name),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        let instance_id = match read_required_instance_id(payload, "instance_id") {
            Ok(id) => id,
            Err(error) => {
                issues.push(ProjectionIssue::SkippedTool {
                    service: service_hint.clone(),
                    tool: Some(original_name),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        let service_name = match read_required_string(payload, "service_name") {
            Ok(name) => name,
            Err(error) => {
                issues.push(ProjectionIssue::SkippedTool {
                    service: service_hint,
                    tool: Some(original_name),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        if down.contains_key(&instance_id) {
            continue;
        }
        let schema = match payload.get("input_schema") {
            Some(Value::Object(map)) => Some(map.clone()),
            _ => {
                issues.push(ProjectionIssue::DegradedTool {
                    service: service_name.clone(),
                    tool: original_name.clone(),
                });
                None
            }
        };
        parsed.push((
            payload,
            original_name,
            canonical_tool_name,
            instance_id,
            service_name,
            schema,
        ));
    }
    (parsed, issues)
}

/// Build the gateway's streamable-http axum router (no bind; the caller owns the listener).
pub(crate) fn streamable_http_router(server: GatewayServer, path: &str) -> axum::Router {
    let frame_sink = gateway_frame_sink(&server);
    let caller = server.caller.clone();
    let binding = server.fs_binding();
    let path = normalize_http_path(path);
    let in_flight = Arc::clone(&server.in_flight);
    let serving = server.clone();
    let service: StreamableHttpService<GatewayServer, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(serving.clone()),
            Default::default(),
            // Inclusive gateway: every request is served statelessly, but the
            // per-request SEP-2575/SEP-2243 metadata stays optional — bare
            // legacy callers (curl, old SDKs) are served as 2025-03-26, and
            // clients that do send the metadata keep working. JSON responses
            // for simple request/response, SSE fallback when a notification
            // precedes the response.
            StreamableHttpServerConfig::default()
                .with_legacy_session_mode(false)
                .with_json_response(true),
        );
    let router = axum::Router::new().nest_service(&path, service);
    let router = if let Some(frame_sink) = frame_sink {
        router.layer(axum::middleware::from_fn(move |request, next| {
            record_gateway_frames(Some(frame_sink.clone()), caller.clone(), request, next)
        }))
    } else {
        router
    };
    let router = router.layer(axum::middleware::from_fn(relax_stateless_contract));
    // The FS catalog is not an MCP endpoint: it sits beside the streamable
    // service, outside the JSON-RPC shims and frame recording.
    let catalog = axum::Router::new()
        .route(
            &fs_catalog_path(&path),
            axum::routing::post(fs_catalog_route),
        )
        .with_state(server);
    router
        .merge(catalog)
        .layer(axum::middleware::from_fn(move |request, next| {
            fs_binding_guard(binding.clone(), request, next)
        }))
        .layer(axum::middleware::from_fn(move |request, next| {
            intercept_client_cancellations(Arc::clone(&in_flight), request, next)
        }))
}

/// Client cancellations for session-scoped serving: rmcp drops
/// `notifications/cancelled` POSTs before any handler sees them, and a
/// cancelled call that keeps running is exactly the bug class RR-04 exists
/// for. This layer intercepts the notification and signals the matching
/// in-flight call's watch channel — but only when the client scopes both
/// the call and the cancel with a `Mcp-Session-Id` header. A session header
/// is the protocol's only correlation scope: it makes the notification
/// uniquely attributable to the request that declared the same session.
/// A headless cancel carries no sender identity at all, so honoring it
/// could only ever abandon somebody else's call (any concurrent headless
/// client can present the same id); headless notifications are answered
/// 202 and signal nothing. Everything else passes through untouched.
async fn intercept_client_cancellations(
    in_flight: std::sync::Arc<
        std::sync::Mutex<HashMap<String, (tokio::sync::watch::Sender<bool>, u64)>>,
    >,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if request.method() != axum::http::Method::POST {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let request_bytes = match axum::body::to_bytes(body, RELAX_STATELESS_BODY_LIMIT).await {
        Ok(bytes) => bytes,
        // Same rejection rmcp would produce for an oversized body.
        Err(_) => {
            use axum::response::IntoResponse;
            return axum::http::StatusCode::PAYLOAD_TOO_LARGE.into_response();
        }
    };
    let parsed: Result<serde_json::Value, _> = serde_json::from_slice(&request_bytes);
    let is_cancellation = parsed.as_ref().is_ok_and(|value| {
        value.get("method").and_then(serde_json::Value::as_str)
            == Some("notifications/cancelled")
            && value.get("id").is_none()
    });
    if !is_cancellation {
        // Scope marker for the handler's cancellation registry: bare
        // JSON-RPC ids collide across concurrent sessions, so both sides
        // of the correlation carry the session.
        let mut parts = parts;
        parts.extensions.insert(GatewayClientSessionMarker(
            gateway_session_marker(&parts.headers),
        ));
        return next
            .run(axum::extract::Request::from_parts(
                parts,
                axum::body::Body::from(request_bytes),
            ))
            .await;
    }
    if let Some(request_id) = parsed
        .as_ref()
        .ok()
        .and_then(|value| value.get("params"))
        .and_then(|params| params.get("requestId"))
    {
        // Only a session-scoped notification is attributable: without the
        // header there is no way to tell whose call this cancel names, so
        // it signals nothing (and headless calls never register). The
        // handler side keys the registry with this same session-scoped
        // serialization, and the FIRST in-flight registration per key owns
        // it: a notification can only ever signal the request it belongs
        // to, never a concurrent same-id duplicate.
        if let Some(session_scope) = gateway_session_marker(&parts.headers) {
            let key = format!(
                "{}\u{1}{}",
                session_scope,
                serde_json::to_string(request_id).unwrap_or_default()
            );
            if let Some((sender, _)) = in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&key)
            {
                sender.send_replace(true);
            }
        }
    }
    // Notifications take no reply beyond the acceptance status.
    use axum::response::IntoResponse;
    axum::http::StatusCode::ACCEPTED.into_response()
}

/// Body size cap for the inclusive-gateway shim; requests larger than this
/// pass through untouched (rmcp enforces its own body limit).
const RELAX_STATELESS_BODY_LIMIT: usize = 16 * 1024 * 1024;

/// Inclusive-gateway shim: absorb protocol gaps for callers that don't
/// implement the stateless request contract (curl, quick scripts, older
/// SDKs). Only ever ADDS what is absent — a caller's explicit header or
/// `_meta` is never rewritten, and partial `_meta` passes through so rmcp's
/// validation still reports exactly what a half-implemented client must add.
///
/// - Widens an incomplete `Accept` header to the streamable contract
///   (`application/json, text/event-stream`); rmcp 406s anything narrower,
///   including curl's default `*/*`.
/// - Requests with no `_meta` at all get the two stateless-required keys
///   injected (`io.modelcontextprotocol/protocolVersion`, and an empty
///   `io.modelcontextprotocol/clientCapabilities`). The version comes from
///   the `MCP-Protocol-Version` header when present (header and `_meta` must
///   agree); with no header both default to `2025-03-26`, matching rmcp's
///   bare-request peer assumption.
async fn relax_stateless_contract(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let accept = request
        .headers()
        .get(axum::http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !accept.contains("application/json") || !accept.contains("text/event-stream") {
        request.headers_mut().insert(
            axum::http::header::ACCEPT,
            axum::http::HeaderValue::from_static("application/json, text/event-stream"),
        );
    }

    if request.method() == axum::http::Method::POST {
        let (mut parts, body) = request.into_parts();
        let header_version = parts
            .headers
            .get("MCP-Protocol-Version")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = match axum::body::to_bytes(body, RELAX_STATELESS_BODY_LIMIT).await {
            Ok(bytes) => bytes,
            // Same rejection rmcp would produce for an oversized body.
            Err(_) => {
                use axum::response::IntoResponse;
                return axum::http::StatusCode::PAYLOAD_TOO_LARGE.into_response();
            }
        };
        let bytes = if bytes.is_empty() {
            bytes
        } else {
            match inject_stateless_meta(&bytes, header_version) {
                Some((json, echo_version)) => {
                    // rmcp rejects `_meta.protocolVersion` without a matching
                    // `MCP-Protocol-Version` header; echo one only when the
                    // caller sent none (an existing header is never rewritten
                    // — a caller whose header and _meta disagree fails loudly
                    // in dispatch instead of being silently "fixed").
                    if let Some(version) = echo_version {
                        if !parts.headers.contains_key("MCP-Protocol-Version") {
                            if let Ok(value) = axum::http::HeaderValue::from_str(&version) {
                                parts.headers.insert("MCP-Protocol-Version", value);
                            }
                        }
                    }
                    json
                }
                None => bytes,
            }
        };
        request = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
    }

    next.run(request).await
}

/// Fill the stateless-required request metadata a caller omitted: the
/// `io.modelcontextprotocol/protocolVersion` key and the
/// `io.modelcontextprotocol/clientCapabilities` key. The version comes from
/// the caller's `MCP-Protocol-Version` header, else from their `_meta`, else
/// defaults to `2025-03-26` (rmcp's bare-request peer assumption). Returns
/// the rewritten body plus the version to echo into an absent
/// `MCP-Protocol-Version` header, or `None` when the body is not a JSON-RPC
/// request (`initialize`, notifications) or already carries everything.
fn inject_stateless_meta(
    body: &[u8],
    header_version: Option<String>,
) -> Option<(axum::body::Bytes, Option<String>)> {
    const META_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
    const META_CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";

    let mut value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object_mut()?;
    if object.get("method").and_then(serde_json::Value::as_str) == Some("initialize") {
        return None;
    }
    if !object.contains_key("id") {
        return None; // notifications carry no request meta
    }
    let params = object
        .entry("params")
        .or_insert_with(|| serde_json::Value::Object(Default::default()));
    let params = params.as_object_mut()?;
    // Per-key fill: add only what the caller omitted. A caller that names a
    // version is treated as speaking the stateless contract — their values
    // are never rewritten, so an unsupported version still fails loudly in
    // dispatch with the supported list attached.
    let meta = match params.get_mut("_meta") {
        Some(serde_json::Value::Object(meta)) => meta,
        Some(_) => return None, // non-object _meta: caller's payload, untouched
        None => {
            params.insert(
                "_meta".to_string(),
                serde_json::Value::Object(Default::default()),
            );
            params
                .get_mut("_meta")
                .and_then(serde_json::Value::as_object_mut)
                .expect("just inserted")
        }
    };
    let meta_version = meta
        .get(META_VERSION_KEY)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let effective_version = match &meta_version {
        Some(version) => version.clone(),
        None => header_version.unwrap_or_else(|| "2025-03-26".to_string()),
    };
    let mut added = false;
    if meta_version.is_none() {
        meta.insert(
            META_VERSION_KEY.to_string(),
            serde_json::Value::String(effective_version.clone()),
        );
        added = true;
    }
    if !meta.contains_key(META_CAPABILITIES_KEY) {
        meta.insert(META_CAPABILITIES_KEY.to_string(), serde_json::json!({}));
        added = true;
    }
    if !added {
        return None;
    }
    let bytes = serde_json::to_vec(&value).ok()?;
    Some((axum::body::Bytes::from(bytes), Some(effective_version)))
}

/// The store-attached sink on in-daemon routers; a standalone gateway (no
/// daemon opened telemetry) opens the shared telemetry file itself on first
/// build. Failure to open never blocks the gateway.
fn gateway_frame_sink(server: &GatewayServer) -> Option<std::sync::Arc<dyn FrameTelemetry>> {
    let manager = server.store.config_manager();
    let config = match manager.load_app_config_or_default() {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(%error, "gateway telemetry config unavailable");
            return None;
        }
    };
    if !config.diagnostics.frames.enabled || !config.diagnostics.frames.capture_gateway {
        return None;
    }
    if let Some(sink) = server.store.frame_telemetry() {
        return Some(sink);
    }
    let path = crate::telemetry::db_path(manager);
    match crate::telemetry::TelemetryLog::open(path, &config.diagnostics) {
        Ok(log) => {
            let sink: std::sync::Arc<dyn FrameTelemetry> = log;
            server.store.set_frame_telemetry(Some(sink.clone()));
            Some(sink)
        }
        Err(error) => {
            tracing::warn!(%error, "gateway frame telemetry unavailable");
            None
        }
    }
}

/// Cap on buffered gateway bodies. GET streams are never buffered at all
/// (see [`record_gateway_frames`]); SSE POST responses stream through with a
/// line tee instead of buffering.
const MAX_FRAME_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Internal per-HTTP-request correlation passed through rmcp request extensions.
#[derive(Clone)]
pub(crate) struct GatewayFrameCallId(pub String);

/// The client session scope a POST belongs to, injected by the cancellation
/// interceptor so the tool-call handler keys its in-flight registry with the
/// same session the client's `notifications/cancelled` POST will carry.
/// `None` marks a headless POST — a scope no cancel can ever be attributed
/// to, so such calls are not registered and not cancellable.
#[derive(Clone)]
pub(crate) struct GatewayClientSessionMarker(pub Option<String>);

/// Session scope of a gateway POST: `Some` when the client declares an
/// `Mcp-Session-Id` header, `None` when it does not. The literal value is
/// kept verbatim — a client explicitly declaring `stateless` forms its own
/// scope, disjoint from headless requests. A cancel notification arrives on
/// the same session as the call it cancels, so both sides derive the same
/// scope from the same header; a POST without the header correlates with
/// nothing.
fn gateway_session_marker(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Records every JSON-RPC envelope crossing the gateway's HTTP boundary:
/// request body in = ↑, response body out = ↓, grouped by the client's
/// `Mcp-Session-Id` (stateless requests without one share a mount-level
/// session). The gateway serves each POST statelessly — rmcp builds a
/// per-request `OneshotTransport` internally — so there is no persistent
/// `Transport<RoleServer>` to tee; the HTTP body IS the frame.
///
/// Only POST crosses a recordable boundary: GET is the SSE listen channel
/// (unbounded stream), DELETE carries no JSON-RPC body.
async fn record_gateway_frames(
    frame_sink: Option<std::sync::Arc<dyn FrameTelemetry>>,
    caller: Option<String>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let Some(sink) = frame_sink else {
        return next.run(request).await;
    };
    if request.method() != axum::http::Method::POST {
        return next.run(request).await;
    }
    let session_id = request
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(|value| format!("gw:{value}"))
        .unwrap_or_else(|| {
            format!(
                "gw:stateless:{}",
                caller.clone().unwrap_or_else(|| "direct".to_string())
            )
        });
    let (mut parts, body) = request.into_parts();
    let request_bytes = axum::body::to_bytes(body, MAX_FRAME_BODY_BYTES)
        .await
        .unwrap_or_default();
    let call_id = business_gateway_call_id(&request_bytes);
    if let Some(call_id) = &call_id {
        parts.extensions.insert(GatewayFrameCallId(call_id.clone()));
    }
    emit_gateway_frames(
        &sink,
        &session_id,
        "up",
        &caller,
        &request_bytes,
        call_id.as_deref(),
    );
    let response = next
        .run(axum::extract::Request::from_parts(
            parts,
            axum::body::Body::from(request_bytes),
        ))
        .await;
    let (parts, body) = response.into_parts();
    let is_sse = parts
        .headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"));
    if is_sse {
        // Stream through untouched; tee complete `data:` lines as they flow so
        // long-running tools keep their incremental progress pushes.
        let stream = body.into_data_stream().map(move |chunk| {
            if let Ok(bytes) = &chunk {
                emit_gateway_frames(
                    &sink,
                    &session_id,
                    "down",
                    &caller,
                    bytes,
                    call_id.as_deref(),
                );
            }
            chunk
        });
        return axum::response::Response::from_parts(parts, axum::body::Body::from_stream(stream));
    }
    let response_bytes = axum::body::to_bytes(body, MAX_FRAME_BODY_BYTES)
        .await
        .unwrap_or_default();
    emit_gateway_frames(
        &sink,
        &session_id,
        "down",
        &caller,
        &response_bytes,
        call_id.as_deref(),
    );
    axum::response::Response::from_parts(parts, axum::body::Body::from(response_bytes))
}

fn business_gateway_call_id(bytes: &[u8]) -> Option<String> {
    let envelope: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    envelope.get("id")?;
    match envelope.get("method").and_then(|value| value.as_str()) {
        Some("tools/call" | "prompts/get" | "resources/read") => Some(super::new_gateway_call_id()),
        _ => None,
    }
}

/// Parse every JSON-RPC envelope inside `bytes` (a POST body is one envelope;
/// an SSE chunk contributes its complete `data:` lines) and record a frame per
/// envelope. Non-JSON bytes are skipped — only valid envelopes are frames.
fn emit_gateway_frames(
    sink: &std::sync::Arc<dyn FrameTelemetry>,
    session_id: &str,
    direction: &str,
    caller: &Option<String>,
    bytes: &[u8],
    request_id: Option<&str>,
) {
    let text = String::from_utf8_lossy(bytes);
    let mut envelopes = Vec::new();
    for line in text.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(envelope) = serde_json::from_str::<serde_json::Value>(data.trim()) {
                envelopes.push(envelope);
            }
        } else if line.trim_start().starts_with('{') {
            if let Ok(envelope) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                envelopes.push(envelope);
            }
        }
    }
    for envelope in envelopes {
        let mut record = mcpstore::telemetry::FrameRecord::new(session_id, "gateway", direction);
        record.caller = caller.clone();
        record.request_id = request_id.map(str::to_string);
        record.transport = Some("streamable-http".to_string());
        // The client identity rides on the initialize handshake.
        if envelope.get("method").and_then(|value| value.as_str()) == Some("initialize") {
            record.peer = envelope
                .pointer("/params/clientInfo/name")
                .and_then(|value| value.as_str())
                .map(str::to_string);
        }
        record.from_envelope(&envelope);
        record.payload = envelope.to_string();
        record.size_bytes = record.payload.len() as i64;
        sink.record_frame(record);
    }
}

pub(crate) fn normalize_http_path(path: &str) -> String {
    if path.is_empty() || path == "/" {
        return "/mcp".to_string();
    }
    let normalized = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    normalized.trim_end_matches('/').to_string()
}

#[cfg(test)]
mod frame_tests {
    use super::*;
    use std::time::Duration;

    async fn json_reply() -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({"jsonrpc":"2.0","id":1,"result":{"tools":[]}}))
    }

    async fn sse_reply() -> impl axum::response::IntoResponse {
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"done\":true}}\n\n",
        )
    }

    fn frame_router(sink: std::sync::Arc<crate::telemetry::TelemetryLog>) -> axum::Router {
        let dyn_sink: std::sync::Arc<dyn FrameTelemetry> = sink;
        axum::Router::new()
            .route("/mcp", axum::routing::post(json_reply))
            .route(
                "/mcp/sse",
                axum::routing::post(sse_reply).get(|| async { "stream" }),
            )
            .layer(axum::middleware::from_fn(move |request, next| {
                record_gateway_frames(
                    Some(std::sync::Arc::clone(&dyn_sink)),
                    Some("claude".to_string()),
                    request,
                    next,
                )
            }))
    }

    #[tokio::test]
    async fn records_json_post_pair_with_initialize_identity() {
        let dir = std::env::temp_dir().join(format!("mcpstore-frames-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway-frames.db");
        let _ = std::fs::remove_file(&path);
        let log = crate::telemetry::TelemetryLog::open(
            &path,
            &mcpstore::config::DiagnosticsConfig::default(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = frame_router(std::sync::Arc::clone(&log));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();

        let initialize = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2026-07-28",
                "clientInfo": { "name": "claude-code", "version": "1.0" },
                "capabilities": {}
            }
        });
        let response = client
            .post(format!("http://{addr}/mcp"))
            .json(&initialize)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        std::thread::sleep(Duration::from_millis(300));

        let frames = log.frame_history("gw:stateless:claude", 50).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].face, "gateway");
        assert_eq!(frames[0].direction, "up");
        assert_eq!(frames[0].method.as_deref(), Some("initialize"));
        assert_eq!(frames[0].kind, "request");
        assert_eq!(frames[0].caller.as_deref(), Some("claude"));
        assert_eq!(frames[0].peer.as_deref(), Some("claude-code"));
        assert_eq!(frames[0].jsonrpc_id.as_deref(), Some("1"));

        assert_eq!(frames[1].direction, "down");
        assert_eq!(frames[1].kind, "response");
        assert_eq!(frames[1].method, None);
        assert_eq!(frames[1].transport.as_deref(), Some("streamable-http"));
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn records_sse_data_lines_and_skips_get() {
        let dir = std::env::temp_dir().join(format!("mcpstore-frames-sse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway-frames.db");
        let _ = std::fs::remove_file(&path);
        let log = crate::telemetry::TelemetryLog::open(
            &path,
            &mcpstore::config::DiagnosticsConfig::default(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = frame_router(std::sync::Arc::clone(&log));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();

        // SSE POST: the data-line frame is recorded, body still streams through.
        let response = client
            .post(format!("http://{addr}/mcp/sse"))
            .send()
            .await
            .unwrap();
        let body = response.text().await.unwrap();
        assert!(body.contains("\"done\":true"));
        // GET never records.
        client
            .get(format!("http://{addr}/mcp/sse"))
            .send()
            .await
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));

        // No request body was sent; only the response data line became a frame.
        let frames = log.frame_history("gw:stateless:claude", 50).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].direction, "down");
        assert_eq!(frames[0].jsonrpc_id.as_deref(), Some("2"));
        assert_eq!(frames[0].kind, "response");
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn disabled_gateway_capture_does_not_poll_the_request_body() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tower::ServiceExt;

        let polled = std::sync::Arc::new(AtomicBool::new(false));
        let body_polled = std::sync::Arc::clone(&polled);
        let mut emitted = false;
        let stream = futures_util::stream::poll_fn(move |_| {
            body_polled.store(true, Ordering::Relaxed);
            if emitted {
                std::task::Poll::Ready(None)
            } else {
                emitted = true;
                std::task::Poll::Ready(Some(Ok::<_, std::io::Error>(
                    axum::body::Bytes::from_static(b"{}"),
                )))
            }
        });
        let router = axum::Router::new()
            .route("/mcp", axum::routing::post(|| async { "ok" }))
            .layer(axum::middleware::from_fn(|request, next| {
                record_gateway_frames(None, None, request, next)
            }));
        let response = router
            .oneshot(
                axum::http::Request::post("/mcp")
                    .body(axum::body::Body::from_stream(stream))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(!polled.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn standalone_gateway_does_not_open_frame_db_when_capture_is_disabled() {
        let dir = std::env::temp_dir().join(format!(
            "mcpstore-standalone-frames-disabled-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = MCPStore::setup_with_options(mcpstore::StoreOptions {
            config_path: Some(dir.join("mcp.json").to_string_lossy().into_owned()),
            store: Some(mcpstore::JsonStoreConfig::memory()),
            ..mcpstore::StoreOptions::default()
        })
        .unwrap();
        let mut config = store.config_manager().load_app_config_or_default().unwrap();
        config.diagnostics.frames.capture_gateway = false;
        store.config_manager().save_app_config(&config).unwrap();
        let server = GatewayServer {
            store: std::sync::Arc::clone(&store),
            scope: ScopeRef::Store,
            instance_id: None,
            session_key: None,
            scope_label: "store".to_string(),
            catalog: GatewayCatalog::blank(
                std::sync::Arc::clone(&store),
                ScopeRef::Store,
                None,
                None,
            ),
            management: std::sync::Arc::new(GatewayManagementTools::default()),
            caller: None,
            call_log: GatewayCallLog::new(),
            tool_call_budget: super::tools::GATEWAY_TOOL_CALL_BUDGET,
            routing_probe_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            in_flight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            cancellation_generation: Arc::new(
                std::sync::atomic::AtomicU64::new(0),
            ),
        };

        assert!(gateway_frame_sink(&server).is_none());
        assert!(!crate::telemetry::db_path(store.config_manager()).exists());
        drop(server);
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }
}
