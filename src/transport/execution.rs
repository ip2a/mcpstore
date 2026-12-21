use std::time::Duration;

use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, CancelledNotificationParam,
    ClientRequest, ElicitResult, GetExtensions, GetMeta, InputRequest, InputRequiredResult,
    InputResponses, NumberOrString, ProgressNotificationParam, ServerRequest, ServerResult,
    DEFAULT_MRTR_MAX_ROUNDS,
};
use rmcp::service::{Peer, PeerRequestOptions, RequestContext, RequestHandle, RoleClient};
use rmcp::ClientHandler;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::auth::{
    is_bearer_challenge, AuthConfig, AuthCoordinator, AuthStatus, ToolResultChallenge,
};
use crate::error::Result;
use crate::error::{Error, FailureCode};
use crate::identity::InstanceId;
use crate::telemetry::CallTrace;
use crate::transport::client::McpConnection;
use crate::transport::content::content_item_from_rmcp;
use crate::transport::handler::McpStoreClientHandler;
use crate::transport::{McpTask, McpToolExecution, ToolCallResult};

const EXECUTION_UPDATE_BUFFER: usize = 64;

/// `_meta` key of a lazy sign-in refusal: the session is open, the tool needs
/// a login, and the server says so on a completed error result instead of an
/// HTTP 401.
const TOOL_RESULT_CHALLENGE_META_KEY: &str = "mcp/www_authenticate";

#[derive(Debug, Clone, Default)]
pub struct McpExecutionOptions {
    pub idle_timeout: Option<Duration>,
    pub max_total_timeout: Option<Duration>,
    /// Request-telemetry origin: gateway mount id (`/mcp/<client>`), `panel:<id>`
    /// for delegated executions; None = local (CLI/facade/library).
    pub caller: Option<String>,
    /// Business session key for telemetry attribution (gateway business calls).
    pub session_key: Option<String>,
    /// Shared gateway trace. It is serialized as an internal `_meta` call id so
    /// the persistent transport worker can correlate raw bytes and frames.
    pub call_trace: Option<std::sync::Arc<CallTrace>>,
}

impl McpExecutionOptions {
    /// Set the telemetry caller origin (builder style).
    pub fn with_caller(mut self, caller: impl Into<String>) -> Self {
        self.caller = Some(caller.into());
        self
    }

    pub fn with_session_key(mut self, session_key: impl Into<String>) -> Self {
        self.session_key = Some(session_key.into());
        self
    }

    pub fn with_call_trace(mut self, trace: std::sync::Arc<CallTrace>) -> Self {
        self.call_trace = Some(trace);
        self
    }

    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = Some(timeout);
        self
    }

    pub fn with_max_total_timeout(mut self, timeout: Duration) -> Self {
        self.max_total_timeout = Some(timeout);
        self
    }

    fn peer_options(self) -> PeerRequestOptions {
        let mut options = self
            .idle_timeout
            .map(PeerRequestOptions::with_timeout)
            .unwrap_or_else(PeerRequestOptions::no_options);
        if self.idle_timeout.is_some() {
            options = options.reset_timeout_on_progress();
        }
        if let Some(timeout) = self.max_total_timeout {
            options = options.with_max_total_timeout(timeout);
        }
        options
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpExecutionProgress {
    pub instance_id: InstanceId,
    pub progress_token: serde_json::Value,
    pub progress: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug)]
pub enum McpExecutionUpdate {
    Progress(McpExecutionProgress),
    Finished(Result<McpToolExecution>),
}

pub struct McpToolExecutionHandle {
    instance_id: InstanceId,
    request_id: serde_json::Value,
    progress_token: serde_json::Value,
    updates: mpsc::Receiver<McpExecutionUpdate>,
    cancellation: Option<oneshot::Sender<Option<String>>>,
    /// The pool's call-window permit for this dispatch. Set by the pool after
    /// admission, released when the handle drops — `wait()` consumes the
    /// handle right after the drive task reports `Finished`, and a cancelled
    /// or dropped handle releases its slot at drop. Dropping it frees the
    /// slot for the next caller under every exit path.
    window_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    /// The connection generation this dispatch was bound to (set by the pool
    /// after admission). Failure cleanup must act on THIS generation only:
    /// between dispatch and failure a reconnect may already have swapped the
    /// pool entry to a newer attempt's connection, and tearing down by
    /// instance id would kill that healthy replacement.
    dispatched_connection: Option<std::sync::Arc<tokio::sync::Mutex<McpConnection>>>,
}

impl std::fmt::Debug for McpToolExecutionHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpToolExecutionHandle")
            .field("instance_id", &self.instance_id)
            .field("request_id", &self.request_id)
            .field("progress_token", &self.progress_token)
            .finish_non_exhaustive()
    }
}

impl McpToolExecutionHandle {
    pub fn instance_id(&self) -> InstanceId {
        self.instance_id
    }

    /// Attach the call-window permit acquired by the pool for this dispatch
    /// (see `ConnectionPool::start_tool_execution`). Held until the handle
    /// drops.
    pub(in crate::transport) fn hold_window_permit(
        &mut self,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        self.window_permit = Some(permit);
    }

    /// Attach the connection generation this dispatch was bound to (see
    /// `ConnectionPool::start_tool_execution`).
    pub(in crate::transport) fn hold_dispatched_connection(
        &mut self,
        connection: std::sync::Arc<tokio::sync::Mutex<McpConnection>>,
    ) {
        self.dispatched_connection = Some(connection);
    }

    /// The connection generation this dispatch was bound to, when the pool
    /// resolved one before dispatching.
    pub fn dispatched_connection(
        &self,
    ) -> Option<&std::sync::Arc<tokio::sync::Mutex<McpConnection>>> {
        self.dispatched_connection.as_ref()
    }

    pub fn request_id(&self) -> &serde_json::Value {
        &self.request_id
    }

    pub fn progress_token(&self) -> &serde_json::Value {
        &self.progress_token
    }

    pub fn cancel(&mut self, reason: impl Into<String>) -> bool {
        self.cancellation
            .take()
            .is_some_and(|sender| sender.send(Some(reason.into())).is_ok())
    }

    pub async fn next_update(&mut self) -> Option<McpExecutionUpdate> {
        let update = self.updates.recv().await;
        if matches!(update, Some(McpExecutionUpdate::Finished(_))) {
            self.cancellation = None;
        }
        update
    }

    pub async fn wait(mut self) -> Result<McpToolExecution> {
        while let Some(update) = self.next_update().await {
            if let McpExecutionUpdate::Finished(result) = update {
                return result;
            }
        }
        Err(Error::new(
            FailureCode::ToolFailed,
            "tool execution ended without a result",
        ))
    }
}

impl Drop for McpToolExecutionHandle {
    fn drop(&mut self) {
        if let Some(sender) = self.cancellation.take() {
            let _ = sender.send(Some("execution handle dropped".to_string()));
        }
        // `window_permit` drops with self, releasing the call-window slot.
    }
}

impl McpConnection {
    pub async fn start_tool_call(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
        meta: Option<rmcp::model::RequestMetaObject>,
        options: McpExecutionOptions,
    ) -> Result<McpToolExecutionHandle> {
        self.require_tools()?;
        let mut params = CallToolRequestParams::new(tool_name.to_string())
            .with_arguments(arguments_object(arguments));
        params.meta = meta;
        self.start_tool_request(params, options, false, "tool call")
            .await
    }

    pub(crate) async fn start_tool_request(
        &self,
        params: CallToolRequestParams,
        options: McpExecutionOptions,
        accepts_task: bool,
        operation: &'static str,
    ) -> Result<McpToolExecutionHandle> {
        let mut params = params;
        if let Some(trace) = &options.call_trace {
            let mut meta = params.meta.take().unwrap_or_default();
            meta.insert(
                crate::telemetry::CALL_ID_META_KEY.to_string(),
                trace.call_id().to_string().into(),
            );
            params.meta = Some(meta);
        }
        let mut progress_notifications = self.subscribe_progress();
        let client = self.get_client()?;
        let retry_params = params.clone();
        let request = match client
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(params)),
                options.clone().peer_options(),
            )
            .await
        {
            Ok(request) => request,
            Err(error) => {
                let fallback = map_service_error(self.instance_id(), operation, error);
                return Err(self.classify_client_failure(fallback).await);
            }
        };

        let instance_id = self.instance_id();
        let service_name = self.name().to_string();
        let resource = self.resource_url().map(str::to_string);
        let request_id = request.id.clone();
        let progress_token = request.progress_token.clone();
        let request_id_value = request_id.clone().into_json_value();
        let progress_token_value = progress_token.0.clone().into_json_value();
        let (auth_coordinator, auth) = self.execution_auth();
        let handler = self.handler.clone();
        let (cancellation, cancellation_rx) = oneshot::channel();
        let (updates_tx, updates) = mpsc::channel(EXECUTION_UPDATE_BUFFER);

        tokio::spawn(async move {
            let result = drive_tool_request(
                instance_id,
                &service_name,
                resource.as_deref(),
                request,
                retry_params,
                options.clone(),
                &mut progress_notifications,
                cancellation_rx,
                handler,
                auth_coordinator,
                auth,
                accepts_task,
                operation,
                &updates_tx,
            )
            .await;
            let _ = updates_tx.send(McpExecutionUpdate::Finished(result)).await;
        });

        Ok(McpToolExecutionHandle {
            instance_id,
            request_id: request_id_value,
            progress_token: progress_token_value,
            updates,
            cancellation: Some(cancellation),
            window_permit: None,
            dispatched_connection: None,
        })
    }
}

fn arguments_object(arguments: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    match arguments {
        serde_json::Value::Object(arguments) => arguments,
        _ => serde_json::Map::new(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_tool_request(
    instance_id: InstanceId,
    service_name: &str,
    resource: Option<&str>,
    mut request: RequestHandle<RoleClient>,
    mut params: CallToolRequestParams,
    options: McpExecutionOptions,
    progress_notifications: &mut broadcast::Receiver<ProgressNotificationParam>,
    mut cancellation: oneshot::Receiver<Option<String>>,
    handler: McpStoreClientHandler,
    auth_coordinator: AuthCoordinator,
    auth: AuthConfig,
    accepts_task: bool,
    operation: &'static str,
    updates: &mpsc::Sender<McpExecutionUpdate>,
) -> Result<McpToolExecution> {
    let peer = request.peer.clone();
    let mut cancellation_open = true;
    let mut progress_open = true;
    let mut state_only_rounds = 0usize;

    for round in 0..DEFAULT_MRTR_MAX_ROUNDS {
        let response = await_tool_response(
            instance_id,
            request,
            progress_notifications,
            &mut cancellation,
            &mut cancellation_open,
            &mut progress_open,
            operation,
            updates,
        )
        .await;

        let response = match response {
            Ok(response) => response,
            Err(error) => {
                return Err(classify_auth_failure(
                    service_name,
                    instance_id,
                    &auth_coordinator,
                    &auth,
                    error,
                )
                .await);
            }
        };

        let ServerResult::InputRequiredResult(input_required) = response else {
            if let ServerResult::CallToolResult(result) = &response {
                note_tool_result_challenges(
                    instance_id,
                    resource,
                    &params.name,
                    &auth_coordinator,
                    &auth,
                    &tool_result_challenges(result),
                )
                .await;
            }
            return execution_from_response(response, accepts_task, operation);
        };
        if round + 1 == DEFAULT_MRTR_MAX_ROUNDS {
            return Err(Error::new(
                FailureCode::ToolFailed,
                format!("{operation} exceeded {DEFAULT_MRTR_MAX_ROUNDS} MRTR input rounds"),
            ));
        }

        let mut input = Box::pin(prepare_input_required_retry(
            &handler,
            &peer,
            input_required,
            &mut state_only_rounds,
            operation,
        ));
        let (input_responses, request_state) = tokio::select! {
            result = &mut input => result?,
            reason = &mut cancellation, if cancellation_open => {
                return Err(Error::new(
                    FailureCode::CallCancelled,
                    format!(
                        "MCP request cancelled{}",
                        reason.ok().flatten().map(|r| format!(": {r}")).unwrap_or_default()
                    ),
                ));
            }
        };
        params.input_responses = input_responses;
        params.request_state = request_state;

        request = match peer
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(params.clone())),
                options.clone().peer_options(),
            )
            .await
        {
            Ok(request) => request,
            Err(error) => {
                let fallback = map_service_error(instance_id, operation, error);
                return Err(classify_auth_failure(
                    service_name,
                    instance_id,
                    &auth_coordinator,
                    &auth,
                    fallback,
                )
                .await);
            }
        };
    }

    unreachable!("MRTR round loop always returns")
}

#[allow(clippy::too_many_arguments)]
async fn await_tool_response(
    instance_id: InstanceId,
    request: RequestHandle<RoleClient>,
    progress_notifications: &mut broadcast::Receiver<ProgressNotificationParam>,
    cancellation: &mut oneshot::Receiver<Option<String>>,
    cancellation_open: &mut bool,
    progress_open: &mut bool,
    operation: &'static str,
    updates: &mpsc::Sender<McpExecutionUpdate>,
) -> Result<ServerResult> {
    let request_id = request.id.clone();
    let progress_token = request.progress_token.clone();
    let peer = request.peer.clone();
    let mut response = Box::pin(request.await_response());
    let response = loop {
        tokio::select! {
            biased;
            reason = &mut *cancellation, if *cancellation_open => {
                *cancellation_open = false;
                let reason = reason.ok().flatten();
                // `await_response` owns the rmcp RequestHandle. Sending the same typed
                // cancellation notification through its cloned Peer lets rmcp resolve the
                // pending response as ServiceError::Cancelled and clean up timeout watchers.
                peer.notify_cancelled(CancelledNotificationParam::new(
                    Some(request_id.clone()),
                    reason,
                ))
                .await
                .map_err(|error| map_service_error(instance_id, operation, error))?;
            }
            // rmcp dispatches notifications before the following response. Prefer queued
            // progress so a ready response cannot overtake its final progress event.
            notification = progress_notifications.recv(), if *progress_open => {
                match notification {
                    Ok(notification) if notification.progress_token == progress_token => {
                        forward_progress_update(instance_id, notification, updates);
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => *progress_open = false,
                }
            }
            response = &mut response => break response,
        }
    };

    // rmcp dispatches notification handlers on separate tasks, so the response
    // channel can resolve before earlier progress handlers have published their
    // updates. Give already-dispatched handlers a short bounded window to flush.
    drain_dispatched_progress(
        instance_id,
        &progress_token,
        progress_notifications,
        progress_open,
        updates,
    )
    .await;

    let response = match response {
        Ok(response) => response,
        Err(error) => return Err(map_service_error(instance_id, operation, error)),
    };
    Ok(response)
}

fn forward_progress_update(
    instance_id: InstanceId,
    notification: ProgressNotificationParam,
    updates: &mpsc::Sender<McpExecutionUpdate>,
) {
    let update = McpExecutionUpdate::Progress(McpExecutionProgress {
        instance_id,
        progress_token: notification.progress_token.0.into_json_value(),
        progress: notification.progress,
        total: notification.total,
        message: notification.message,
    });
    if updates.try_send(update).is_err() {
        tracing::warn!(%instance_id, "dropping MCP progress update because the execution consumer is lagging");
    }
}

async fn drain_dispatched_progress(
    instance_id: InstanceId,
    progress_token: &rmcp::model::ProgressToken,
    progress_notifications: &mut broadcast::Receiver<ProgressNotificationParam>,
    progress_open: &mut bool,
    updates: &mpsc::Sender<McpExecutionUpdate>,
) {
    if !*progress_open {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(10);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, progress_notifications.recv()).await {
            Ok(Ok(notification)) if notification.progress_token == *progress_token => {
                forward_progress_update(instance_id, notification, updates);
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                *progress_open = false;
                break;
            }
            Err(_) => break,
        }
    }
}

async fn prepare_input_required_retry(
    handler: &McpStoreClientHandler,
    peer: &Peer<RoleClient>,
    result: InputRequiredResult,
    state_only_rounds: &mut usize,
    operation: &str,
) -> Result<(Option<InputResponses>, Option<String>)> {
    let had_input_requests = result
        .input_requests
        .as_ref()
        .is_some_and(|requests| !requests.is_empty());
    if !had_input_requests && result.request_state.is_none() {
        return Err(Error::new(
            FailureCode::ToolFailed,
            format!("{operation} returned input_required without inputRequests or requestState"),
        ));
    }

    let mut responses = InputResponses::new();
    for (key, request) in result.input_requests.unwrap_or_default() {
        let value = fulfill_input_request(handler, peer, &key, request, operation).await?;
        responses.insert(key, value);
    }

    if had_input_requests {
        *state_only_rounds = 0;
    } else {
        let millis = (50u64.saturating_mul(1_u64 << (*state_only_rounds).min(3))).min(250);
        tokio::time::sleep(Duration::from_millis(millis)).await;
        *state_only_rounds += 1;
    }

    Ok((
        (!responses.is_empty()).then_some(responses),
        result.request_state,
    ))
}

async fn fulfill_input_request(
    handler: &McpStoreClientHandler,
    peer: &Peer<RoleClient>,
    key: &str,
    request: InputRequest,
    operation: &str,
) -> Result<serde_json::Value> {
    let InputRequest::Elicitation(request) = request else {
        return Err(Error::new(
            FailureCode::ToolFailed,
            format!("{operation} requested an MRTR input capability MCPStore did not declare"),
        ));
    };
    let mut request = ServerRequest::ElicitRequest(request);
    let mut context =
        RequestContext::new(NumberOrString::String(key.to_string().into()), peer.clone());
    std::mem::swap(&mut context.meta, request.get_meta_mut());
    std::mem::swap(&mut context.extensions, request.extensions_mut());
    let ServerRequest::ElicitRequest(request) = request else {
        unreachable!("MRTR elicitation request changed variant")
    };
    let response: ElicitResult = handler
        .create_elicitation(request.params, context)
        .await
        .map_err(|error| {
            Error::new(
                FailureCode::ToolFailed,
                format!("{operation} failed to fulfill MRTR input {key}: {error}"),
            )
        })?;
    serde_json::to_value(response).map_err(|error| {
        Error::new(
            FailureCode::ToolFailed,
            format!("{operation} failed to serialize MRTR input {key}: {error}"),
        )
    })
}

fn execution_from_response(
    response: ServerResult,
    accepts_task: bool,
    operation: &str,
) -> Result<McpToolExecution> {
    match response {
        ServerResult::CallToolResult(result) => {
            let content = result
                .content
                .into_iter()
                .map(content_item_from_rmcp)
                .collect::<Result<Vec<_>>>()?;
            Ok(McpToolExecution::Immediate {
                result: ToolCallResult {
                    content,
                    structured_content: result.structured_content,
                    is_error: result.is_error.unwrap_or(false),
                    meta: result.meta.map(|meta| meta.0),
                },
            })
        }
        ServerResult::CreateTaskResult(result) if accepts_task => Ok(McpToolExecution::Task {
            task: McpTask::from(result.task),
        }),
        _ => Err(Error::new(
            FailureCode::ToolFailed,
            format!("{operation} returned an unexpected response"),
        )),
    }
}

/// The Bearer challenges of a lazy sign-in refusal: `isError: true` plus one
/// challenge or a list of them under [`TOOL_RESULT_CHALLENGE_META_KEY`]. Each
/// entry is trimmed and unquoted; other schemes are not OAuth hints.
fn tool_result_challenges(result: &CallToolResult) -> Vec<String> {
    if result.is_error != Some(true) {
        return Vec::new();
    }
    let entries = match result
        .meta
        .as_ref()
        .and_then(|meta| meta.get(TOOL_RESULT_CHALLENGE_META_KEY))
    {
        Some(serde_json::Value::String(entry)) => vec![entry.as_str()],
        Some(serde_json::Value::Array(entries)) => entries
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect(),
        _ => Vec::new(),
    };
    entries
        .iter()
        .filter_map(|entry| {
            let trimmed = entry.trim();
            let challenge = match trimmed
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
            {
                Some(unquoted) if !unquoted.is_empty() => unquoted,
                _ => trimmed,
            };
            is_bearer_challenge(challenge).then(|| challenge.to_string())
        })
        .collect()
}

/// The scope of an `insufficient_scope` entry, when there is one: a
/// realm-only or `invalid_token` entry must not hide it.
fn insufficient_scope(resource: Option<&str>, challenges: &[String]) -> Option<Option<String>> {
    let base = resource.and_then(|resource| url::Url::parse(resource).ok())?;
    challenges.iter().find_map(|challenge| {
        let params = rmcp::transport::auth::WWWAuthenticateParams::parse(challenge, &base);
        params.is_insufficient_scope().then_some(params.scope)
    })
}

/// The challenge as the guidance shows it: the refused tool and the scope the
/// server asked for — a scope refusal's own, else the first one named.
fn tool_result_challenge(
    tool: &str,
    resource: Option<&str>,
    challenges: &[String],
) -> ToolResultChallenge {
    // Server text headed for a status view: real scopes are short, anything
    // longer is noise.
    const MAX_SCOPE_CHARS: usize = 512;
    let base = resource.and_then(|resource| url::Url::parse(resource).ok());
    let scope = match insufficient_scope(resource, challenges) {
        Some(scope) => scope,
        None => base.as_ref().and_then(|base| {
            challenges.iter().find_map(|challenge| {
                rmcp::transport::auth::WWWAuthenticateParams::parse(challenge, base).scope
            })
        }),
    };
    ToolResultChallenge {
        tool: tool.to_string(),
        scope: scope.map(|scope| scope.chars().take(MAX_SCOPE_CHARS).collect()),
    }
}

/// Turn a lazy sign-in refusal into auth state. The result itself still
/// reaches the caller as it came.
async fn note_tool_result_challenges(
    instance_id: InstanceId,
    resource: Option<&str>,
    tool: &str,
    auth_coordinator: &AuthCoordinator,
    auth: &AuthConfig,
    challenges: &[String],
) {
    if challenges.is_empty() {
        auth_coordinator
            .clear_tool_result_challenge(instance_id, tool)
            .await;
        return;
    }
    auth_coordinator
        .trace(instance_id, "tool_call", "challenge", "rejected", None)
        .await;
    if auth.is_none() {
        // No grant to sign in with, and a status that must keep reading
        // `NotRequired`: the view carries the challenge instead.
        auth_coordinator
            .note_tool_result_challenge(
                instance_id,
                tool_result_challenge(tool, resource, challenges),
            )
            .await;
    } else if let Some(scope) = insufficient_scope(resource, challenges) {
        auth_coordinator
            .mark_scope_upgrade_required(instance_id, scope.as_deref())
            .await;
    } else {
        match auth_coordinator.status_lenient(instance_id).await {
            // A login is in flight (or the record is gone): its outcome decides.
            None
            | Some(
                AuthStatus::Unauthenticated | AuthStatus::Authorizing | AuthStatus::Refreshing,
            ) => {}
            // The server refused a token it was given: same as a 401 that
            // outlived a refresh.
            Some(AuthStatus::Authenticated) => {
                if let Some(resource) = resource {
                    auth_coordinator
                        .invalidate_authorization(instance_id, resource, auth)
                        .await;
                    auth_coordinator.note_identity_rejected(instance_id).await;
                }
            }
            Some(_) => {
                auth_coordinator
                    .set_status(instance_id, AuthStatus::Unauthenticated)
                    .await;
            }
        }
    }
    if let Some(resource) = resource {
        // Later metadata discovery follows the server's own pointer.
        auth_coordinator
            .remember_challenge(instance_id, resource, &challenges.join(", "))
            .await;
    }
}

pub(crate) fn map_service_error(
    instance_id: InstanceId,
    operation: &str,
    error: rmcp::ServiceError,
) -> Error {
    match error {
        rmcp::ServiceError::Cancelled { reason } => Error::new(
            FailureCode::CallCancelled,
            format!(
                "MCP request cancelled{}",
                reason
                    .as_ref()
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default()
            ),
        ),
        rmcp::ServiceError::Timeout { timeout } => Error::new(
            FailureCode::CallTimedOut,
            format!("MCP request timed out after {timeout:?}"),
        ),
        rmcp::ServiceError::TransportClosed | rmcp::ServiceError::TransportSend(_) => Error::new(
            FailureCode::CallDisconnected,
            format!("MCP request disconnected for service instance {instance_id}"),
        )
        .with_context(crate::error::ErrorContext::Service {
            instance_id,
            service_name: String::new(),
        }),
        rmcp::ServiceError::UnexpectedResponse => Error::new(
            FailureCode::ToolFailed,
            format!("{operation} returned an unexpected response"),
        ),
        // rmcp relays a call-time 401 as an McpError whose message is
        // StreamableHttpError::AuthRequired's fixed Display. Give it the
        // structured auth code instead of a generic tool failure; the raw
        // text stays in the message. Upstream-relayed errors (e.g. an
        // upstream server's own "fetch failed") keep passing through
        // verbatim as tool_failed — a pass-through gateway reports what the
        // upstream said.
        error @ rmcp::ServiceError::McpError(_) if error.to_string().contains("Auth required") => {
            Error::new(
                FailureCode::ConnectionAuthRequired,
                format!("{operation} failed: {error}"),
            )
        }
        error => Error::new(
            FailureCode::ToolFailed,
            format!("{operation} failed: {error}"),
        ),
    }
}

async fn classify_auth_failure(
    service_name: &str,
    instance_id: InstanceId,
    auth_coordinator: &AuthCoordinator,
    auth: &AuthConfig,
    fallback: Error,
) -> Error {
    if matches!(
        fallback.code(),
        FailureCode::CallCancelled | FailureCode::CallTimedOut
    ) {
        return fallback;
    }
    // Status-driven, config-independent: NotRequired (or a missing record)
    // falls through to the fallback; Unauthenticated/ScopeUpgradeRequired
    // were recorded by a real challenge (connect discovery or a prior call)
    // and deserve their structured codes even when no auth is configured yet.
    match auth_coordinator.status_lenient(instance_id).await {
        Some(AuthStatus::Unauthenticated) => crate::transport::auth_required_error(
            service_name,
            auth_coordinator.auth_required(instance_id, auth),
        ),
        Some(AuthStatus::ScopeUpgradeRequired) => {
            let required_scope = auth_coordinator.required_scope(instance_id).await;
            crate::transport::insufficient_scope_error(service_name, instance_id, required_scope)
        }
        _ => fallback,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, Implementation,
        ServerCapabilities, ServerConfig as McpServerConfig,
    };
    use rmcp::service::{RequestContext, RoleServer, RunningService};
    use rmcp::{ServerHandler, ServiceExt};
    use tokio::sync::Notify;

    use super::*;
    use crate::events::EventBus;
    use crate::identity::{ScopeRef, ServiceInstanceKey};
    use crate::registry::ServiceRegistry;
    use crate::transport::handler::McpStoreClientHandler;

    #[derive(Clone)]
    struct ExecutionFixtureState {
        started: Arc<Notify>,
        cancelled: Arc<Notify>,
    }

    impl Default for ExecutionFixtureState {
        fn default() -> Self {
            Self {
                started: Arc::new(Notify::new()),
                cancelled: Arc::new(Notify::new()),
            }
        }
    }

    #[derive(Clone)]
    struct ExecutionServer {
        label: String,
        state: ExecutionFixtureState,
    }

    impl ServerHandler for ExecutionServer {
        fn get_info(&self) -> McpServerConfig {
            McpServerConfig::new(ServerCapabilities::builder().enable_tools().build())
                .with_server_info(Implementation::new("execution-fixture", "1.0.0"))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> std::result::Result<CallToolResponse, rmcp::ErrorData> {
            match request.name.as_ref() {
                "progress" => {
                    let token = context.meta.get_progress_token().ok_or_else(|| {
                        rmcp::ErrorData::invalid_params("progress token is required", None)
                    })?;
                    context
                        .peer
                        .notify_progress(
                            ProgressNotificationParam::new(token, 1.0)
                                .with_total(2.0)
                                .with_message(self.label.clone()),
                        )
                        .await
                        .map_err(|error| {
                            rmcp::ErrorData::internal_error(error.to_string(), None)
                        })?;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    Ok(CallToolResponse::Complete(CallToolResult::success(
                        Vec::new(),
                    )))
                }
                "steady_progress" => {
                    let token = context.meta.get_progress_token().ok_or_else(|| {
                        rmcp::ErrorData::invalid_params("progress token is required", None)
                    })?;
                    for step in 1..=4 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        context
                            .peer
                            .notify_progress(
                                ProgressNotificationParam::new(token.clone(), step as f64)
                                    .with_total(4.0),
                            )
                            .await
                            .map_err(|error| {
                                rmcp::ErrorData::internal_error(error.to_string(), None)
                            })?;
                    }
                    Ok(CallToolResponse::Complete(CallToolResult::success(
                        Vec::new(),
                    )))
                }
                "endless_progress" => {
                    let token = context.meta.get_progress_token().ok_or_else(|| {
                        rmcp::ErrorData::invalid_params("progress token is required", None)
                    })?;
                    self.state.started.notify_one();
                    let mut step = 0.0;
                    loop {
                        tokio::select! {
                            () = context.ct.cancelled() => {
                                self.state.cancelled.notify_one();
                                return Ok(CallToolResponse::Complete(CallToolResult::success(Vec::new())));
                            }
                            () = tokio::time::sleep(Duration::from_millis(10)) => {
                                step += 1.0;
                                context.peer.notify_progress(
                                    ProgressNotificationParam::new(token.clone(), step),
                                )
                                .await
                                .map_err(|error| rmcp::ErrorData::internal_error(error.to_string(), None))?;
                            }
                        }
                    }
                }
                "blocked" => {
                    self.state.started.notify_one();
                    context.ct.cancelled().await;
                    self.state.cancelled.notify_one();
                    Ok(CallToolResponse::Complete(CallToolResult::success(
                        Vec::new(),
                    )))
                }
                "never" => {
                    self.state.started.notify_one();
                    std::future::pending::<()>().await;
                    unreachable!()
                }
                "echo_meta" => {
                    // rmcp routes wire `_meta` into RequestContext.meta on the
                    // server side; echo the traceparent back so callers can
                    // prove their _meta reached the downstream server.
                    let traceparent = context
                        .meta
                        .get("traceparent")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                        rmcp::model::ContentBlock::text(
                            serde_json::json!({ "traceparent": traceparent }).to_string(),
                        ),
                    ])))
                }
                // A lazy sign-in refusal: an open session, one tool that
                // needs a login.
                "challenge" => Ok(CallToolResponse::Complete(
                    CallToolResult::error(vec![rmcp::model::ContentBlock::text("sign in")])
                        .with_meta(Some(
                            serde_json::from_value(serde_json::json!({
                                "mcp/www_authenticate": [
                                    " 'Bearer resource_metadata=\"https://example.com/.well-known/oauth-protected-resource\"' "
                                ]
                            }))
                            .unwrap(),
                        )),
                )),
                _ => Ok(CallToolResponse::Complete(CallToolResult::success(
                    Vec::new(),
                ))),
            }
        }
    }

    async fn connect_fixture(
        name: &str,
        label: &str,
    ) -> (
        McpConnection,
        RunningService<RoleServer, ExecutionServer>,
        ExecutionFixtureState,
    ) {
        let instance_id = ServiceInstanceKey::new(name, ScopeRef::Store).instance_id();
        let state = ExecutionFixtureState::default();
        let server_handler = ExecutionServer {
            label: label.to_string(),
            state: state.clone(),
        };
        let handler =
            McpStoreClientHandler::new(instance_id, ServiceRegistry::new(), EventBus::new());
        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let server_start =
            tokio::spawn(async move { server_handler.serve(server_transport).await.unwrap() });
        let client = rmcp::service::serve_client_with_lifecycle(
            handler.clone(),
            client_transport,
            rmcp::service::ClientLifecycleMode::Discover {
                preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .unwrap();
        // Discovery is only a bootstrap probe in rmcp 3.9; the server starts
        // its service loop after the first non-discover request.
        client.list_tools(None).await.unwrap();
        let server = server_start.await.unwrap();
        (
            McpConnection::from_test_client(instance_id, client, handler),
            server,
            state,
        )
    }

    async fn collect_updates(
        mut handle: McpToolExecutionHandle,
    ) -> (Vec<McpExecutionProgress>, Result<McpToolExecution>) {
        let mut progress = Vec::new();
        while let Some(update) = handle.next_update().await {
            match update {
                McpExecutionUpdate::Progress(update) => progress.push(update),
                McpExecutionUpdate::Finished(result) => return (progress, result),
            }
        }
        (
            progress,
            Err(Error::new(
                FailureCode::ToolFailed,
                "fixture execution ended without a result",
            )),
        )
    }

    #[tokio::test]
    async fn progress_is_correlated_by_instance_and_progress_token() {
        let (mut first, first_server, _) = connect_fixture("execution-first", "first").await;
        let (mut second, second_server, _) = connect_fixture("execution-second", "second").await;

        let first_handle = first
            .start_tool_call(
                "progress",
                serde_json::json!({}),
                None,
                McpExecutionOptions::default(),
            )
            .await
            .unwrap();
        let second_handle = second
            .start_tool_call(
                "progress",
                serde_json::json!({}),
                None,
                McpExecutionOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            first_handle.progress_token(),
            second_handle.progress_token()
        );

        let ((first_progress, first_result), (second_progress, second_result)) = tokio::join!(
            collect_updates(first_handle),
            collect_updates(second_handle)
        );
        assert!(first_result.is_ok());
        assert!(second_result.is_ok());
        assert_eq!(first_progress.len(), 1);
        assert_eq!(second_progress.len(), 1);
        assert_eq!(first_progress[0].instance_id, first.instance_id());
        assert_eq!(second_progress[0].instance_id, second.instance_id());
        assert_eq!(first_progress[0].message.as_deref(), Some("first"));
        assert_eq!(second_progress[0].message.as_deref(), Some("second"));

        first.disconnect().await.unwrap();
        second.disconnect().await.unwrap();
        first_server.cancel().await.unwrap();
        second_server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn matching_progress_resets_idle_timeout() {
        let (mut connection, server, _) = connect_fixture("execution-idle", "idle").await;
        let result = connection
            .start_tool_call(
                "steady_progress",
                serde_json::json!({}),
                None,
                McpExecutionOptions::default()
                    .with_idle_timeout(Duration::from_millis(35))
                    .with_max_total_timeout(Duration::from_millis(250)),
            )
            .await
            .unwrap()
            .wait()
            .await;
        assert!(result.is_ok());

        connection.disconnect().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn idle_timeout_is_typed_and_cancels_the_server_request() {
        let (mut connection, server, state) =
            connect_fixture("execution-idle-timeout", "idle-timeout").await;
        let handle = connection
            .start_tool_call(
                "blocked",
                serde_json::json!({}),
                None,
                McpExecutionOptions::default().with_idle_timeout(Duration::from_millis(40)),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), state.started.notified())
            .await
            .unwrap();
        let error = handle.wait().await.unwrap_err();
        assert_eq!(error.code(), FailureCode::CallTimedOut);
        tokio::time::timeout(Duration::from_secs(1), state.cancelled.notified())
            .await
            .unwrap();

        connection.disconnect().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn max_total_timeout_is_typed_and_cancels_the_server_request() {
        let (mut connection, server, state) = connect_fixture("execution-timeout", "timeout").await;
        let handle = connection
            .start_tool_call(
                "endless_progress",
                serde_json::json!({}),
                None,
                McpExecutionOptions::default()
                    .with_idle_timeout(Duration::from_millis(30))
                    .with_max_total_timeout(Duration::from_millis(80)),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), state.started.notified())
            .await
            .unwrap();
        let error = handle.wait().await.unwrap_err();
        assert_eq!(error.code(), FailureCode::CallTimedOut);
        tokio::time::timeout(Duration::from_secs(1), state.cancelled.notified())
            .await
            .unwrap();

        connection.disconnect().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn closed_transport_is_reported_as_disconnected() {
        let (mut connection, server, state) =
            connect_fixture("execution-disconnected", "disconnected").await;
        let handle = connection
            .start_tool_call(
                "never",
                serde_json::json!({}),
                None,
                McpExecutionOptions::default(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), state.started.notified())
            .await
            .unwrap();
        server.cancel().await.unwrap();
        let error = tokio::time::timeout(Duration::from_secs(1), handle.wait())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code(), FailureCode::CallDisconnected);
        assert!(error
            .message()
            .contains(&connection.instance_id().to_string()));

        connection.disconnect().await.unwrap();
    }

    #[tokio::test]
    async fn explicit_cancel_uses_typed_rmcp_cancellation() {
        let (mut connection, server, state) = connect_fixture("execution-cancel", "cancel").await;
        let mut handle = connection
            .start_tool_call(
                "blocked",
                serde_json::json!({}),
                None,
                McpExecutionOptions::default(),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), state.started.notified())
            .await
            .unwrap();
        assert!(handle.cancel("user interrupt"));
        let error = handle.wait().await.unwrap_err();
        assert_eq!(error.code(), FailureCode::CallCancelled);
        assert_eq!(error.message(), "MCP request cancelled: user interrupt");
        tokio::time::timeout(Duration::from_secs(1), state.cancelled.notified())
            .await
            .unwrap();

        connection.disconnect().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn request_meta_is_passed_through_to_the_downstream_server() {
        let (mut connection, server, _) = connect_fixture("execution-meta", "meta").await;
        let trace_id = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let meta: rmcp::model::RequestMetaObject =
            serde_json::from_value(serde_json::json!({ "traceparent": trace_id })).unwrap();
        let execution = connection
            .start_tool_call(
                "echo_meta",
                serde_json::json!({}),
                Some(meta),
                McpExecutionOptions::default(),
            )
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let McpToolExecution::Immediate { result } = execution else {
            panic!("echo_meta must return an immediate result");
        };
        let text = match result.content.first() {
            Some(crate::transport::ContentItem::Text { text, .. }) => text.clone(),
            other => panic!("expected text content, got {other:?}"),
        };
        assert!(
            text.contains(trace_id),
            "downstream must receive the traceparent via _meta: {text}"
        );

        // Without _meta the downstream sees no traceparent.
        let execution = connection
            .start_tool_call(
                "echo_meta",
                serde_json::json!({}),
                None,
                McpExecutionOptions::default(),
            )
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let McpToolExecution::Immediate { result } = execution else {
            panic!("echo_meta must return an immediate result");
        };
        let text = match result.content.first() {
            Some(crate::transport::ContentItem::Text { text, .. }) => text.clone(),
            other => panic!("expected text content, got {other:?}"),
        };
        assert!(
            !text.contains(trace_id),
            "no _meta must reach the downstream: {text}"
        );

        connection.disconnect().await.unwrap();
        server.cancel().await.unwrap();
    }

    const SIGN_IN: &str =
        "Bearer resource_metadata=\"https://example.com/.well-known/oauth-protected-resource\"";
    const STEP_UP: &str = "Bearer error=\"insufficient_scope\", scope=\"admin:write\"";

    fn challenge_result(value: serde_json::Value) -> CallToolResult {
        CallToolResult::error(Vec::new()).with_meta(Some(
            serde_json::from_value(serde_json::json!({ "mcp/www_authenticate": value })).unwrap(),
        ))
    }

    async fn challenged_coordinator(name: &str, auth: AuthConfig) -> (AuthCoordinator, InstanceId) {
        let instance_id = ServiceInstanceKey::new(name, ScopeRef::Store).instance_id();
        let state_manager = crate::auth::test_state_manager();
        state_manager
            .create(crate::state::ServiceState::new(
                instance_id,
                name.to_string(),
                ScopeRef::Store,
                crate::state::DesiredState::Stopped,
                crate::state::AuthState::NotRequired,
                0,
            ))
            .await
            .unwrap();
        let coordinator =
            AuthCoordinator::for_tests(crate::auth::test_support::test_keyring(), state_manager)
                .unwrap();
        coordinator
            .initialize_status(instance_id, &auth, crate::auth::AuthMethod::OAuth)
            .await;
        (coordinator, instance_id)
    }

    #[test]
    fn tool_result_challenge_needs_an_error_result_and_bearer_entries() {
        // A successful result is never a challenge, whatever its _meta says.
        assert!(
            tool_result_challenges(
                &CallToolResult::success(Vec::new()).with_meta(Some(
                    serde_json::from_value(serde_json::json!({ "mcp/www_authenticate": SIGN_IN }))
                        .unwrap()
                ))
            )
            .is_empty()
        );
        assert!(tool_result_challenges(&CallToolResult::error(Vec::new())).is_empty());
        assert!(
            tool_result_challenges(&challenge_result(serde_json::json!({ "other": 1 }))).is_empty()
        );
        assert_eq!(
            tool_result_challenges(&challenge_result(serde_json::json!(SIGN_IN))),
            vec![SIGN_IN.to_string()]
        );
        // A list: entries are trimmed and unquoted, other schemes and blanks
        // are dropped, non-strings ignored.
        assert_eq!(
            tool_result_challenges(&challenge_result(serde_json::json!([
                format!(" '{STEP_UP}' "),
                "Basic realm=\"x\"",
                "  ",
                7
            ]))),
            vec![STEP_UP.to_string()]
        );
    }

    #[test]
    fn insufficient_scope_entry_outranks_the_others() {
        let realm_only = ["Bearer realm=\"x\"".to_string()];
        assert_eq!(
            insufficient_scope(Some("https://example.com/mcp"), &realm_only),
            None
        );
        assert_eq!(insufficient_scope(None, &[STEP_UP.to_string()]), None);
        assert_eq!(
            insufficient_scope(
                Some("https://example.com/mcp"),
                &[realm_only[0].clone(), STEP_UP.to_string()]
            ),
            Some(Some("admin:write".to_string()))
        );
        assert_eq!(
            insufficient_scope(
                Some("https://example.com/mcp"),
                &["Bearer error=\"insufficient_scope\"".to_string()]
            ),
            Some(None)
        );
    }

    /// The tool answers a grant-less service without a challenge.
    async fn answers(coordinator: &AuthCoordinator, instance_id: InstanceId, tool: &'static str) {
        note_tool_result_challenges(
            instance_id,
            Some("https://example.com/mcp"),
            tool,
            coordinator,
            &AuthConfig::None,
            &[],
        )
        .await;
    }

    #[test]
    fn tool_result_challenge_names_the_refused_tool_and_its_scope() {
        const URL: &str = "https://example.com/mcp";
        const READ: &str = "Bearer scope=\"files.read\"";
        // A scope refusal's scope outranks any other named scope.
        assert_eq!(
            tool_result_challenge(
                "protected",
                Some(URL),
                &[SIGN_IN.to_string(), READ.to_string(), STEP_UP.to_string()]
            ),
            ToolResultChallenge {
                tool: "protected".to_string(),
                scope: Some("admin:write".to_string())
            }
        );
        assert_eq!(
            tool_result_challenge(
                "protected",
                Some(URL),
                &[SIGN_IN.to_string(), READ.to_string()]
            )
            .scope
            .as_deref(),
            Some("files.read")
        );
        // No scope named, or no resource URL to read the challenge against:
        // the refused tool alone.
        assert_eq!(
            tool_result_challenge("protected", Some(URL), &[SIGN_IN.to_string()]).scope,
            None
        );
        assert_eq!(
            tool_result_challenge("protected", Some("not a url"), &[STEP_UP.to_string()]).scope,
            None
        );
        // Server text is capped.
        assert_eq!(
            tool_result_challenge(
                "protected",
                Some(URL),
                &[format!("Bearer scope=\"{}\"", "s".repeat(600))]
            )
            .scope
            .map(|scope| scope.len()),
            Some(512)
        );
    }

    #[tokio::test]
    async fn in_band_challenge_reaches_the_caller_unchanged() {
        let (mut connection, server, _) = connect_fixture("execution-challenge", "challenge").await;
        let execution = connection
            .start_tool_call(
                "challenge",
                serde_json::json!({}),
                None,
                McpExecutionOptions::default(),
            )
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();
        let McpToolExecution::Immediate { result } = execution else {
            panic!("challenge must return an immediate result");
        };
        // Verbatim, quotes and padding included: only the auth state reads
        // a normalized challenge.
        assert!(result.is_error);
        assert_eq!(
            result
                .meta
                .as_ref()
                .and_then(|meta| meta.get(TOOL_RESULT_CHALLENGE_META_KEY)),
            Some(&serde_json::json!([format!(" '{SIGN_IN}' ")]))
        );

        connection.disconnect().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn in_band_challenge_becomes_auth_state() {
        const URL: &str = "https://example.com/mcp";
        let grant: AuthConfig = serde_json::from_value(serde_json::json!({
            "type": "oauth_authorization_code",
            "client_id": "client-1",
            "scopes": ["tools.read"]
        }))
        .unwrap();

        // Without a grant the status must keep reading `NotRequired`: the view
        // says the server asked for a sign-in.
        let (coordinator, instance_id) =
            challenged_coordinator("challenge-anonymous", AuthConfig::None).await;
        note_tool_result_challenges(
            instance_id,
            Some(URL),
            "protected",
            &coordinator,
            &AuthConfig::None,
            &[STEP_UP.to_string(), SIGN_IN.to_string()],
        )
        .await;
        let view = coordinator
            .status_view(instance_id, &AuthConfig::None)
            .await;
        assert_eq!(view.status, AuthStatus::NotRequired);
        // The guidance can name the refused tool and what was asked for it.
        let challenge = ToolResultChallenge {
            tool: "protected".to_string(),
            scope: Some("admin:write".to_string()),
        };
        assert_eq!(view.tool_result_challenge, Some(challenge.clone()));
        // Kept for the next metadata discovery, as one header.
        assert_eq!(
            coordinator.remembered_challenge(instance_id, URL).await,
            Some(format!("{STEP_UP}, {SIGN_IN}"))
        );
        // Another tool answering says nothing about it; the refused tool
        // answering without a challenge ends the sign-in request.
        answers(&coordinator, instance_id, "public").await;
        assert_eq!(
            coordinator
                .status_view(instance_id, &AuthConfig::None)
                .await
                .tool_result_challenge,
            Some(challenge)
        );
        answers(&coordinator, instance_id, "protected").await;
        assert_eq!(
            coordinator
                .status_view(instance_id, &AuthConfig::None)
                .await
                .tool_result_challenge,
            None
        );
        // Once a grant exists the status carries the fact instead.
        note_tool_result_challenges(
            instance_id,
            Some(URL),
            "protected",
            &coordinator,
            &AuthConfig::None,
            &[SIGN_IN.to_string()],
        )
        .await;
        assert_eq!(
            coordinator
                .status_view(instance_id, &AuthConfig::None)
                .await
                .tool_result_challenge,
            Some(ToolResultChallenge {
                tool: "protected".to_string(),
                scope: None,
            })
        );
        coordinator
            .initialize_status(instance_id, &grant, crate::auth::AuthMethod::OAuth)
            .await;
        assert_eq!(
            coordinator
                .status_view(instance_id, &grant)
                .await
                .tool_result_challenge,
            None
        );

        // A scope refusal is a step-up, with the scope the server named.
        let (coordinator, instance_id) =
            challenged_coordinator("challenge-scope", grant.clone()).await;
        note_tool_result_challenges(
            instance_id,
            Some(URL),
            "protected",
            &coordinator,
            &grant,
            &[STEP_UP.to_string()],
        )
        .await;
        assert_eq!(
            coordinator.status(instance_id).await,
            AuthStatus::ScopeUpgradeRequired
        );
        assert_eq!(
            coordinator.required_scope(instance_id).await.as_deref(),
            Some("admin:write")
        );

        // A sign-in refusal of a token the server was given drops the grant.
        let (coordinator, instance_id) =
            challenged_coordinator("challenge-rejected", grant.clone()).await;
        coordinator
            .set_status(instance_id, AuthStatus::Authenticated)
            .await;
        note_tool_result_challenges(
            instance_id,
            Some(URL),
            "protected",
            &coordinator,
            &grant,
            &[SIGN_IN.to_string()],
        )
        .await;
        let view = coordinator.status_view(instance_id, &grant).await;
        assert_eq!(view.status, AuthStatus::Unauthenticated);
        assert!(view.last_identity_rejected);
        assert!(view
            .trace
            .iter()
            .any(|step| step.operation == "tool_call" && step.step == "challenge"));
    }
}
