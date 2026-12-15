use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use rmcp::model::{
    CancelledNotificationParam, ClientCapabilities, ClientConfig, ClientRequest,
    CustomNotification, ElicitRequestParams, ElicitResult, ElicitationCapability,
    FormElicitationCapability, Implementation, ListPromptsRequest, ListResourceTemplatesRequest,
    ListResourcesRequest, ListToolsRequest, PaginatedRequestParams, ProgressNotificationParam,
    ReadResourceRequest, ReadResourceRequestParams, ResourceUpdatedNotificationParam,
    ServerNotification, ServerResult, UrlElicitationCapability,
};
use rmcp::service::{NotificationContext, Peer, RequestContext, RoleClient};
use rmcp::ClientHandler;
use serde::Serialize;
use tokio::sync::{broadcast, Mutex, RwLock};
use tokio::task::JoinSet;

use crate::events::types::EventKind;
use crate::events::{Event, EventBus};
use crate::identity::InstanceId;
use crate::registry::{ServiceRegistry, ToolInfo};
use crate::transport::protocol::send_protocol_request;
use crate::transport::{
    DiscoveredPrompt, DiscoveredResource, DiscoveredResourceTemplate, McpElicitationController,
    McpElicitationSession, McpElicitationSessionOptions,
};

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpClientRuntimeSnapshot {
    pub resources: Vec<DiscoveredResource>,
    pub resource_templates: Vec<DiscoveredResourceTemplate>,
    pub resource_contents: HashMap<String, serde_json::Value>,
    pub prompts: Vec<DiscoveredPrompt>,
}

#[derive(Clone)]
pub(crate) struct McpStoreClientHandler {
    instance_id: InstanceId,
    registry: ServiceRegistry,
    event_bus: EventBus,
    runtime: Arc<RwLock<McpClientRuntimeSnapshot>>,
    notification_work: Arc<Mutex<JoinSet<()>>>,
    progress_notifications: broadcast::Sender<ProgressNotificationParam>,
    elicitation: McpElicitationController,
    /// Pinned MCP protocol version. Only consumed by `get_info` in the
    /// legacy Initialize handshake mode (Auto/Discover carry the version in
    /// their lifecycle mode instead).
    protocol_version: Option<rmcp::model::ProtocolVersion>,
}

impl std::fmt::Debug for McpStoreClientHandler {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpStoreClientHandler")
            .field("instance_id", &self.instance_id)
            .finish_non_exhaustive()
    }
}

impl McpStoreClientHandler {
    pub(crate) fn new(
        instance_id: InstanceId,
        registry: ServiceRegistry,
        event_bus: EventBus,
    ) -> Self {
        Self {
            instance_id,
            registry,
            event_bus,
            runtime: Arc::new(RwLock::new(McpClientRuntimeSnapshot::default())),
            notification_work: Arc::new(Mutex::new(JoinSet::new())),
            progress_notifications: broadcast::channel(128).0,
            elicitation: McpElicitationController::new(instance_id),
            protocol_version: None,
        }
    }

    /// Pins the MCP protocol version the client requests during the legacy
    /// `initialize` handshake. Values are config-validated; anything else is
    /// rejected at config parse time.
    pub(crate) fn with_protocol_version(
        mut self,
        protocol_version: Option<rmcp::model::ProtocolVersion>,
    ) -> Self {
        self.protocol_version = protocol_version;
        self
    }

    pub(crate) fn open_elicitation_session(
        &self,
        options: McpElicitationSessionOptions,
    ) -> Result<McpElicitationSession, ()> {
        self.elicitation.open_session(options)
    }

    pub(crate) fn subscribe_progress(&self) -> broadcast::Receiver<ProgressNotificationParam> {
        self.progress_notifications.subscribe()
    }

    #[cfg(test)]
    pub(crate) async fn snapshot(&self) -> McpClientRuntimeSnapshot {
        self.runtime.read().await.clone()
    }

    async fn track_notification_work(&self, work: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.notification_work.lock().await;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(work);
    }

    pub(crate) async fn handle_subscription_notification(
        &self,
        notification: ServerNotification,
        peer: &Peer<RoleClient>,
    ) {
        match notification {
            ServerNotification::ToolListChangedNotification(_) => self.refresh_tools(peer).await,
            ServerNotification::PromptListChangedNotification(_) => {
                self.refresh_prompts(peer).await
            }
            ServerNotification::ResourceListChangedNotification(_) => {
                self.refresh_resources(peer).await
            }
            ServerNotification::ResourceUpdatedNotification(notification) => {
                self.refresh_resource(notification.params.uri, peer).await
            }
            notification => {
                tracing::warn!(
                    instance_id = %self.instance_id,
                    ?notification,
                    "received an unexpected notification on MCP subscription"
                );
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        let mut tasks = self.notification_work.lock().await;
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }

    async fn publish(&self, kind: EventKind, payload: serde_json::Value) {
        self.event_bus
            .publish(
                Event::new(
                    kind.as_str(),
                    serde_json::json!({
                        "instanceId": self.instance_id,
                        "notification": payload,
                    }),
                ),
                true,
            )
            .await;
    }

    async fn publish_refresh_failure(&self, notification: &'static str, error: impl ToString) {
        let error = error.to_string();
        tracing::warn!(
            instance_id = %self.instance_id,
            notification,
            error = %error,
            "failed to refresh MCP state after server notification"
        );
        self.publish(
            EventKind::McpNotificationFailed,
            serde_json::json!({
                "method": notification,
                "error": error,
            }),
        )
        .await;
    }

    async fn refresh_tools(&self, peer: &Peer<RoleClient>) {
        let mut tools = Vec::new();
        let mut cursor = None;
        loop {
            let result = send_protocol_request(
                peer,
                self.instance_id,
                ClientRequest::ListToolsRequest(ListToolsRequest::with_param(
                    PaginatedRequestParams::default().with_cursor(cursor),
                )),
                "refresh tools",
            )
            .await;
            let page = match result {
                Ok(ServerResult::ListToolsResult(page)) => page,
                Ok(_) => {
                    self.publish_refresh_failure(
                        "notifications/tools/list_changed",
                        "unexpected tools response",
                    )
                    .await;
                    return;
                }
                Err(error) => {
                    self.publish_refresh_failure("notifications/tools/list_changed", error)
                        .await;
                    return;
                }
            };
            tools.extend(page.tools);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let discovered = tools
            .into_iter()
            .map(crate::transport::DiscoveredTool::from)
            .collect::<Vec<_>>();
        let registry_tools = discovered
            .iter()
            .cloned()
            .map(ToolInfo::from)
            .collect::<Vec<_>>();
        if !self
            .registry
            .replace_instance_tools(self.instance_id, registry_tools)
            .await
        {
            self.publish_refresh_failure(
                "notifications/tools/list_changed",
                "service instance is no longer registered",
            )
            .await;
            return;
        }
        self.publish(
            EventKind::McpToolsChanged,
            serde_json::json!({
                "method": "notifications/tools/list_changed",
                "tools": discovered,
            }),
        )
        .await;
    }

    async fn refresh_resources(&self, peer: &Peer<RoleClient>) {
        let mut resources = Vec::new();
        let mut cursor = None;
        loop {
            let result = send_protocol_request(
                peer,
                self.instance_id,
                ClientRequest::ListResourcesRequest(ListResourcesRequest::with_param(
                    PaginatedRequestParams::default().with_cursor(cursor),
                )),
                "refresh resources",
            )
            .await;
            let page = match result {
                Ok(ServerResult::ListResourcesResult(page)) => page,
                Ok(_) => {
                    self.publish_refresh_failure(
                        "notifications/resources/list_changed",
                        "unexpected resources response",
                    )
                    .await;
                    return;
                }
                Err(error) => {
                    self.publish_refresh_failure("notifications/resources/list_changed", error)
                        .await;
                    return;
                }
            };
            resources.extend(page.resources);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let mut templates = Vec::new();
        let mut cursor = None;
        loop {
            let result = send_protocol_request(
                peer,
                self.instance_id,
                ClientRequest::ListResourceTemplatesRequest(
                    ListResourceTemplatesRequest::with_param(
                        PaginatedRequestParams::default().with_cursor(cursor),
                    ),
                ),
                "refresh resource templates",
            )
            .await;
            let page = match result {
                Ok(ServerResult::ListResourceTemplatesResult(page)) => page,
                Ok(_) => {
                    self.publish_refresh_failure(
                        "notifications/resources/list_changed",
                        "unexpected resource templates response",
                    )
                    .await;
                    return;
                }
                Err(error) => {
                    self.publish_refresh_failure("notifications/resources/list_changed", error)
                        .await;
                    return;
                }
            };
            templates.extend(page.resource_templates);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let resources = match resources
            .into_iter()
            .map(|resource| {
                serde_json::to_value(resource)
                    .and_then(serde_json::from_value::<DiscoveredResource>)
            })
            .collect::<std::result::Result<Vec<_>, _>>()
        {
            Ok(resources) => resources,
            Err(error) => {
                self.publish_refresh_failure("notifications/resources/list_changed", error)
                    .await;
                return;
            }
        };
        let templates = match templates
            .into_iter()
            .map(|template| {
                serde_json::to_value(template)
                    .and_then(serde_json::from_value::<DiscoveredResourceTemplate>)
            })
            .collect::<std::result::Result<Vec<_>, _>>()
        {
            Ok(templates) => templates,
            Err(error) => {
                self.publish_refresh_failure("notifications/resources/list_changed", error)
                    .await;
                return;
            }
        };
        {
            let mut runtime = self.runtime.write().await;
            runtime.resources.clone_from(&resources);
            runtime.resource_templates.clone_from(&templates);
        }
        self.publish(
            EventKind::McpResourcesChanged,
            serde_json::json!({
                "method": "notifications/resources/list_changed",
                "resources": resources,
                "resourceTemplates": templates,
            }),
        )
        .await;
    }

    async fn refresh_resource(&self, uri: String, peer: &Peer<RoleClient>) {
        let result = match send_protocol_request(
            peer,
            self.instance_id,
            ClientRequest::ReadResourceRequest(ReadResourceRequest::new(
                ReadResourceRequestParams::new(uri.clone()),
            )),
            "refresh resource",
        )
        .await
        {
            Ok(ServerResult::ReadResourceResult(result)) => result,
            Ok(_) => {
                self.publish_refresh_failure(
                    "notifications/resources/updated",
                    "unexpected resource response",
                )
                .await;
                return;
            }
            Err(error) => {
                self.publish_refresh_failure("notifications/resources/updated", error)
                    .await;
                return;
            }
        };
        let result = match serde_json::to_value(result) {
            Ok(result) => result,
            Err(error) => {
                self.publish_refresh_failure("notifications/resources/updated", error)
                    .await;
                return;
            }
        };
        self.runtime
            .write()
            .await
            .resource_contents
            .insert(uri.clone(), result.clone());
        self.publish(
            EventKind::McpResourceUpdated,
            serde_json::json!({
                "method": "notifications/resources/updated",
                "uri": uri,
                "resource": result,
            }),
        )
        .await;
    }

    async fn refresh_prompts(&self, peer: &Peer<RoleClient>) {
        let mut prompts = Vec::new();
        let mut cursor = None;
        loop {
            let result = send_protocol_request(
                peer,
                self.instance_id,
                ClientRequest::ListPromptsRequest(ListPromptsRequest::with_param(
                    PaginatedRequestParams::default().with_cursor(cursor),
                )),
                "refresh prompts",
            )
            .await;
            let page = match result {
                Ok(ServerResult::ListPromptsResult(page)) => page,
                Ok(_) => {
                    self.publish_refresh_failure(
                        "notifications/prompts/list_changed",
                        "unexpected prompts response",
                    )
                    .await;
                    return;
                }
                Err(error) => {
                    self.publish_refresh_failure("notifications/prompts/list_changed", error)
                        .await;
                    return;
                }
            };
            prompts.extend(page.prompts);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let prompts = match prompts
            .into_iter()
            .map(|prompt| {
                serde_json::to_value(prompt).and_then(serde_json::from_value::<DiscoveredPrompt>)
            })
            .collect::<std::result::Result<Vec<_>, _>>()
        {
            Ok(prompts) => prompts,
            Err(error) => {
                self.publish_refresh_failure("notifications/prompts/list_changed", error)
                    .await;
                return;
            }
        };
        self.runtime.write().await.prompts.clone_from(&prompts);
        self.publish(
            EventKind::McpPromptsChanged,
            serde_json::json!({
                "method": "notifications/prompts/list_changed",
                "prompts": prompts,
            }),
        )
        .await;
    }
}

impl ClientHandler for McpStoreClientHandler {
    fn get_info(&self) -> ClientConfig {
        let elicitation = ElicitationCapability::new()
            .with_form(FormElicitationCapability::new().with_schema_validation(true))
            .with_url(UrlElicitationCapability::new());
        let config = ClientConfig::new(
            ClientCapabilities::builder()
                .enable_elicitation_with(elicitation)
                .enable_tasks()
                .build(),
            Implementation::new("mcpstore", env!("CARGO_PKG_VERSION")),
        );
        match &self.protocol_version {
            Some(version) => config.with_protocol_version(version.clone()),
            None => config,
        }
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, rmcp::ErrorData> {
        Ok(self.elicitation.elicit(request).await)
    }

    async fn on_cancelled(
        &self,
        params: CancelledNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.publish(
            EventKind::McpRequestCancelled,
            serde_json::json!({
                "method": "notifications/cancelled",
                "params": params,
            }),
        )
        .await;
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let _ = self.progress_notifications.send(params.clone());
        self.publish(
            EventKind::McpProgress,
            serde_json::json!({
                "method": "notifications/progress",
                "params": params,
            }),
        )
        .await;
    }

    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        context: NotificationContext<RoleClient>,
    ) {
        let handler = self.clone();
        self.track_notification_work(async move {
            handler.refresh_resource(params.uri, &context.peer).await;
        })
        .await;
    }

    async fn on_resource_list_changed(&self, context: NotificationContext<RoleClient>) {
        let handler = self.clone();
        self.track_notification_work(async move {
            handler.refresh_resources(&context.peer).await;
        })
        .await;
    }

    async fn on_tool_list_changed(&self, context: NotificationContext<RoleClient>) {
        let handler = self.clone();
        self.track_notification_work(async move {
            handler.refresh_tools(&context.peer).await;
        })
        .await;
    }

    async fn on_prompt_list_changed(&self, context: NotificationContext<RoleClient>) {
        let handler = self.clone();
        self.track_notification_work(async move {
            handler.refresh_prompts(&context.peer).await;
        })
        .await;
    }

    async fn on_custom_notification(
        &self,
        notification: CustomNotification,
        _context: NotificationContext<RoleClient>,
    ) {
        self.publish(
            EventKind::McpCustomNotification,
            serde_json::json!({
                "method": notification.method,
                "params": notification.params,
                "recognized": false,
            }),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::time::Duration;

    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, CancelledNotificationParam,
        CustomNotification, ElicitRequest, ElicitRequestParams, ElicitationSchema, InputRequest,
        InputRequests, InputRequiredResult, ListPromptsResult, ListResourceTemplatesResult,
        ListResourcesResult, ListToolsResult, NumberOrString, PaginatedRequestParams,
        ProgressNotificationParam, ProgressToken, Prompt, ReadResourceRequestParams,
        ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ResourceTemplate,
        ServerCapabilities, ServerConfig as McpServerConfig, ServerNotification, Tool,
    };
    use rmcp::service::{RequestContext, RoleServer};
    use rmcp::{ClientHandler, ServerHandler, ServiceExt};
    use serde_json::{json, Map};
    use tokio::sync::RwLock;

    use super::*;
    use crate::identity::{ScopeRef, ServiceInstanceKey};
    use crate::registry::{ConfigRevision, ServiceInstance};

    #[derive(Clone)]
    struct NotificationServer {
        tool_name: Arc<RwLock<String>>,
        subscription_sink: Arc<RwLock<Option<rmcp::service::SubscriptionSink>>>,
    }

    impl ServerHandler for NotificationServer {
        fn get_info(&self) -> McpServerConfig {
            McpServerConfig::new(
                ServerCapabilities::builder()
                    .enable_tools()
                    .enable_tool_list_changed()
                    .enable_resources()
                    .enable_resources_list_changed()
                    .enable_resources_subscribe()
                    .enable_prompts()
                    .enable_prompts_list_changed()
                    .build(),
            )
        }

        fn accepted_subscription_filter(
            &self,
            requested: &rmcp::model::SubscriptionFilter,
        ) -> Option<rmcp::model::SubscriptionFilter> {
            Some(requested.supported_by(&self.get_info().capabilities))
        }

        async fn listen(
            &self,
            context: rmcp::service::SubscriptionContext,
        ) -> Result<(), rmcp::ErrorData> {
            *self.subscription_sink.write().await = Some(context.sink().clone());
            context.cancelled().await;
            self.subscription_sink.write().await.take();
            Ok(())
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, rmcp::ErrorData> {
            let name = self.tool_name.read().await.clone();
            Ok(ListToolsResult::with_all_items(vec![Tool::new(
                name,
                "notification test tool",
                Arc::new(Map::new()),
            )]))
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, rmcp::ErrorData> {
            if request.name.as_ref() != "elicitation" {
                return Ok(CallToolResult::success(Vec::new()).into());
            }
            let Some(responses) = request.input_responses else {
                let mut input_requests = InputRequests::new();
                input_requests.insert(
                    "confirmation".to_string(),
                    InputRequest::Elicitation(ElicitRequest::new(
                        ElicitRequestParams::FormElicitationParams {
                            meta: None,
                            message: "Confirm".to_string(),
                            requested_schema: ElicitationSchema::builder().build().unwrap(),
                        },
                    )),
                );
                return Ok(InputRequiredResult::new(
                    Some(input_requests),
                    Some("opaque-request-state".to_string()),
                )
                .into());
            };
            if request.request_state.as_deref() != Some("opaque-request-state")
                || responses["confirmation"]["action"] != "accept"
                || responses["confirmation"]["content"]["confirmed"] != true
            {
                return Err(rmcp::ErrorData::invalid_params(
                    "MRTR retry did not echo the elicitation response and request state",
                    None,
                ));
            }
            // Echo the traceparent that survived the MRTR retry (params.clone
            // on the client must keep _meta) so the test can assert it.
            let traceparent = context
                .meta
                .get("traceparent")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            Ok(
                CallToolResult::success(vec![rmcp::model::ContentBlock::text(
                    serde_json::json!({ "traceparent": traceparent }).to_string(),
                )])
                .into(),
            )
        }

        async fn list_resources(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourcesResult, rmcp::ErrorData> {
            Ok(ListResourcesResult::with_all_items(vec![Resource::new(
                "test://resource",
                "resource",
            )]))
        }

        async fn list_resource_templates(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListResourceTemplatesResult, rmcp::ErrorData> {
            Ok(ListResourceTemplatesResult::with_all_items(vec![
                ResourceTemplate::new("test://{id}", "template"),
            ]))
        }

        async fn read_resource(
            &self,
            request: ReadResourceRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<ReadResourceResponse, rmcp::ErrorData> {
            Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
                vec![ResourceContents::text("updated", request.uri)],
            )))
        }

        async fn list_prompts(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> Result<ListPromptsResult, rmcp::ErrorData> {
            Ok(ListPromptsResult::with_all_items(vec![Prompt::new(
                "review",
                Some("Review a change"),
                None,
            )]))
        }
    }

    fn instance(service_name: &str) -> ServiceInstance {
        let instance_id = ServiceInstanceKey::new(service_name, ScopeRef::Store).instance_id();
        ServiceInstance {
            instance_id,
            service_name: service_name.to_string(),
            scope: ScopeRef::Store,
            transport: "stdio".to_string(),
            url: None,
            command: Some("test".to_string()),
            tools: Vec::new(),
            effective_config: Map::new(),
            config_revision: ConfigRevision {
                base_revision: 1,
                scope_revision: 0,
            },
            applied_config_revision: Some(ConfigRevision {
                base_revision: 1,
                scope_revision: 0,
            }),
            added_time: 1,
        }
    }

    async fn wait_for_event(bus: &EventBus, event_type: &str) {
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if bus
                    .get_history(100)
                    .await
                    .iter()
                    .any(|event| event.event_type == event_type)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if result.is_err() {
            panic!(
                "timed out waiting for {event_type}; history={:?}",
                bus.get_history(100).await
            );
        }
    }

    #[test]
    fn client_info_declares_only_capabilities_the_handler_implements() {
        let instance_id = ServiceInstanceKey::new("capabilities", ScopeRef::Store).instance_id();
        let handler =
            McpStoreClientHandler::new(instance_id, ServiceRegistry::new(), EventBus::new());

        let info = ClientHandler::get_info(&handler);
        assert_eq!(info.client_info.name, "mcpstore");
        assert_eq!(info.client_info.version, env!("CARGO_PKG_VERSION"));
        assert!(info.capabilities.sampling.is_none());
        assert!(info.capabilities.roots.is_none());
        let elicitation = info.capabilities.elicitation.as_ref().unwrap();
        assert_eq!(
            elicitation
                .form
                .as_ref()
                .and_then(|form| form.schema_validation),
            Some(true)
        );
        assert!(elicitation.url.is_some());
        assert!(info.capabilities.supports_tasks());
    }

    #[tokio::test]
    async fn typed_elicitation_request_is_delivered_and_answered() {
        let instance_id = ServiceInstanceKey::new("elicitation", ScopeRef::Store).instance_id();
        let handler =
            McpStoreClientHandler::new(instance_id, ServiceRegistry::new(), EventBus::new());
        let mut session = handler
            .open_elicitation_session(McpElicitationSessionOptions::default())
            .unwrap();
        let server_handler = NotificationServer {
            tool_name: Arc::new(RwLock::new("tool".to_string())),
            subscription_sink: Arc::new(RwLock::new(None)),
        };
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
        client.list_tools(None).await.unwrap();
        let server = server_start.await.unwrap();
        let mut connection =
            crate::transport::client::McpConnection::from_test_client(instance_id, client, handler);
        let trace_id = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let meta: rmcp::model::RequestMetaObject =
            serde_json::from_value(json!({ "traceparent": trace_id })).unwrap();
        let response = connection
            .start_tool_call(
                "elicitation",
                json!({}),
                Some(meta),
                crate::transport::McpExecutionOptions::default(),
            )
            .await
            .unwrap();
        let request = session.next_request().await.unwrap();
        assert_eq!(request.instance_id(), instance_id);
        request.accept(Some(json!({"confirmed": true}))).unwrap();
        let crate::transport::McpToolExecution::Immediate { result } =
            response.wait().await.unwrap()
        else {
            panic!("elicitation retry must complete immediately");
        };
        // The traceparent must survive the MRTR retry (params.clone on the
        // client keeps _meta across the input_required round-trip).
        let text = match result.content.first() {
            Some(crate::transport::ContentItem::Text { text, .. }) => text.clone(),
            other => panic!("expected text content, got {other:?}"),
        };
        assert!(
            text.contains(trace_id),
            "traceparent must survive the MRTR retry: {text}"
        );

        connection.disconnect().await.unwrap();
        server.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn notifications_refresh_scoped_state_and_publish_domain_events() {
        let registry = ServiceRegistry::new();
        let primary = instance("primary");
        let primary_id = primary.instance_id;
        let untouched = instance("untouched");
        let untouched_id = untouched.instance_id;
        registry.register_instance(primary).await;
        registry.register_instance(untouched).await;
        let event_bus = EventBus::with_history(100);
        let handler = McpStoreClientHandler::new(primary_id, registry.clone(), event_bus.clone());
        let tool_name = Arc::new(RwLock::new("updated_tool".to_string()));
        let subscription_sink = Arc::new(RwLock::new(None));
        let server_handler = NotificationServer {
            tool_name: tool_name.clone(),
            subscription_sink: Arc::clone(&subscription_sink),
        };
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
        client.list_tools(None).await.unwrap();
        let server = server_start.await.unwrap();
        let mut connection = crate::transport::client::McpConnection::from_test_client(
            primary_id,
            client,
            handler.clone(),
        );
        connection
            .refresh_subscription(&HashSet::from(["test://resource".to_string()]))
            .await
            .unwrap();
        let sink = loop {
            if let Some(sink) = subscription_sink.read().await.clone() {
                break sink;
            }
            tokio::task::yield_now().await;
        };

        sink.notify_tool_list_changed().await.unwrap();
        wait_for_event(&event_bus, EventKind::McpToolsChanged.as_str()).await;
        assert!(registry
            .find_tool(primary_id, "updated_tool")
            .await
            .is_some());
        assert!(registry.list_instance_tools(untouched_id).await.is_empty());

        sink.notify_resource_list_changed().await.unwrap();
        wait_for_event(&event_bus, EventKind::McpResourcesChanged.as_str()).await;
        sink.notify_resource_updated("test://resource")
            .await
            .unwrap();
        wait_for_event(&event_bus, EventKind::McpResourceUpdated.as_str()).await;

        sink.notify_prompt_list_changed().await.unwrap();
        wait_for_event(&event_bus, EventKind::McpPromptsChanged.as_str()).await;

        server
            .peer()
            .notify_progress(
                ProgressNotificationParam::new(ProgressToken(NumberOrString::Number(7)), 0.5)
                    .with_total(1.0)
                    .with_message("halfway"),
            )
            .await
            .unwrap();
        server
            .peer()
            .notify_cancelled(CancelledNotificationParam::new(
                // Modern rmcp consumes request-scoped cancellations as
                // subscription control messages instead of invoking the handler.
                None,
                Some("superseded".to_string()),
            ))
            .await
            .unwrap();
        server
            .send_notification(ServerNotification::CustomNotification(
                CustomNotification::new("notifications/example", Some(json!({"value": 1}))),
            ))
            .await
            .unwrap();

        for event_type in [
            EventKind::McpProgress.as_str(),
            EventKind::McpRequestCancelled.as_str(),
            EventKind::McpCustomNotification.as_str(),
        ] {
            wait_for_event(&event_bus, event_type).await;
        }

        let snapshot = handler.snapshot().await;
        assert_eq!(snapshot.resources[0].uri, "test://resource");
        assert_eq!(snapshot.resource_templates[0].uri_template, "test://{id}");
        assert!(snapshot.resource_contents.contains_key("test://resource"));
        assert_eq!(snapshot.prompts[0].name, "review");

        let history = event_bus.get_history(100).await;
        let event_types = history
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<HashSet<_>>();
        assert!(event_types.contains(EventKind::McpToolsChanged.as_str()));
        assert!(event_types.contains(EventKind::McpResourcesChanged.as_str()));
        assert!(event_types.contains(EventKind::McpResourceUpdated.as_str()));
        assert!(event_types.contains(EventKind::McpPromptsChanged.as_str()));
        let custom = history
            .iter()
            .find(|event| event.event_type == EventKind::McpCustomNotification.as_str())
            .unwrap();
        assert_eq!(
            custom.payload["notification"]["method"],
            "notifications/example"
        );
        assert_eq!(custom.payload["notification"]["recognized"], false);

        connection.disconnect().await.unwrap();
        let history_len = event_bus.get_history(100).await.len();
        assert!(sink.notify_tool_list_changed().await.is_err());
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(event_bus.get_history(100).await.len(), history_len);
        server.cancel().await.unwrap();
    }
}
