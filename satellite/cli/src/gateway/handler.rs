use super::catalog::{
    apply_service_routes, resolve_projected_catalog_uri, resolve_projected_prompt,
    resolve_template_instance, service_route_map, DiscoveryKind,
};
use super::search::{
    entries_from_prompts, entries_from_resources, entries_from_templates, parse_search_arguments,
    rank, resource_view, search_payload, search_text, Entry, EntryKind,
};
use super::tools::{
    build_kv_tools, build_openapi_tools, build_prompt_route_tools, build_resource_route_tools,
    build_resource_template_route_tools, build_search_helpers, build_service_tools,
    build_session_state_tools, build_tool_route_tools, deserialize_item, deserialize_items,
};
use super::tools::{
    call_kv_tool, call_openapi_tool, call_prompt_route_tool, call_resource_route_tool,
    call_resource_template_override_tool, call_service_tool, call_session_state_tool,
    call_tool_route_tool, extract_business_session_key, map_store_error,
};
use super::transport::build_tool_bindings;
use super::*;
use serde_json::json;

/// The HTTP request parts rmcp clones into the message extensions: axum
/// middleware inject context there, not on the message extensions directly.
fn gateway_http_parts(
    context: &rmcp::service::RequestContext<rmcp::RoleServer>,
) -> Option<&axum::http::request::Parts> {
    context.extensions.get::<axum::http::request::Parts>()
}

fn gateway_frame_call_id(
    context: &rmcp::service::RequestContext<rmcp::RoleServer>,
) -> Option<String> {
    gateway_http_parts(context)?
        .extensions
        .get::<super::transport::GatewayFrameCallId>()
        .map(|id| id.0.clone())
}

/// String form of a JSON-RPC request id, matching how the router's
/// cancellation interceptor serializes the id from a raw notification body.
fn gateway_request_id_key(id: &rmcp::model::RequestId) -> String {
    serde_json::to_string(&id.clone().into_json_value()).unwrap_or_default()
}

/// Unregister one in-flight call on every exit — including a dropped
/// future — but only while the entry still belongs to this call's
/// registration generation. A concurrent duplicate shares the key without
/// owning it, so a finishing first call must not strip a later call's
/// cancellation (and under the first-wins contract the duplicate never
/// holds the key at all).
struct ClientCancellationGuard {
    registry: Arc<
        std::sync::Mutex<
            HashMap<String, (tokio::sync::watch::Sender<bool>, u64)>,
        >,
    >,
    key: String,
    generation: Option<u64>,
}

impl Drop for ClientCancellationGuard {
    fn drop(&mut self) {
        let Some(generation) = self.generation else {
            return;
        };
        let mut registry = self
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if registry
            .get(&self.key)
            .is_some_and(|(_, owner)| *owner == generation)
        {
            registry.remove(&self.key);
        }
    }
}

impl GatewayServer {
    pub(crate) async fn from_store(
        store: Arc<MCPStore>,
        options: &GatewayOptions,
        caller: Option<String>,
        call_log: Arc<GatewayCallLog>,
    ) -> Result<Self, BoxErr> {
        let scope = options.scope.clone();
        let instance_id = options.instance_id;
        let session_key = options.session_key.clone();
        if let Some(session_key) = session_key.as_deref() {
            store.session_by_key(session_key).status().await?;
        }
        let (bindings, issues) =
            build_tool_bindings(&store, &scope, instance_id, session_key.as_deref()).await?;
        let management = Arc::new(GatewayManagementTools {
            session_state_tools: Arc::new(if options.expose_session_state_tools {
                build_session_state_tools()
            } else {
                HashMap::new()
            }),
            tool_route_tools: Arc::new(if options.expose_tool_route_tools {
                build_tool_route_tools()
            } else {
                HashMap::new()
            }),
            prompt_route_tools: Arc::new(if options.expose_prompt_route_tools {
                build_prompt_route_tools()
            } else {
                HashMap::new()
            }),
            resource_route_tools: Arc::new(if options.expose_resource_route_tools {
                build_resource_route_tools()
                    .into_iter()
                    .chain(build_resource_template_route_tools())
                    .collect()
            } else {
                HashMap::new()
            }),
            openapi_tools: Arc::new(if options.expose_openapi_tools {
                build_openapi_tools()
            } else {
                HashMap::new()
            }),
            service_tools: Arc::new(if options.expose_service_tools {
                build_service_tools()
            } else {
                HashMap::new()
            }),
            kv_tools: Arc::new(if options.expose_kv_tools {
                build_kv_tools()
            } else {
                HashMap::new()
            }),
        });
        // Search helpers are not a management family: permission only at
        // build, residency decided per kind by the activation truth table.
        let search_enabled = options.expose_search_tools;
        let search_helper_defs = Arc::new(if search_enabled {
            build_search_helpers()
        } else {
            HashMap::new()
        });
        // A management tool colliding with a downstream name fails the mount
        // at build (the surface would be ambiguous from day one). Discovery
        // rows start unknown: helpers activate as complete native catalog
        // pages are observed while serving.
        let (snapshot, mut projection) = GatewayCatalog::build_snapshot(
            bindings,
            &management,
            search_enabled,
            &search_helper_defs,
            &DiscoveryRows::default(),
        )
        .map_err(|error| -> BoxErr { error.into() })?;
        projection.extend(issues);
        let catalog = GatewayCatalog::new(
            Arc::clone(&store),
            scope.clone(),
            instance_id,
            session_key.clone(),
            Arc::clone(&management),
            search_enabled,
            search_helper_defs,
            snapshot,
        );
        if let Ok(mut report) = catalog.projection.lock() {
            *report = projection;
        }
        // Mount-lifetime invalidation: tool syncs and route writes publish
        // McpToolsChanged on the local bus (the store owns the upstream
        // connections); mark the snapshot dirty and warm a rebuild. Upstream
        // prompt/resource events clear the affected discovery columns.
        store
            .event_bus()
            .subscribe(
                mcpstore::events::types::EventKind::McpToolsChanged.as_str(),
                0,
                Arc::new(CatalogInvalidator {
                    catalog: Arc::downgrade(&catalog),
                }),
            )
            .await;
        store
            .event_bus()
            .subscribe(
                mcpstore::events::types::EventKind::McpPromptsChanged.as_str(),
                0,
                Arc::new(DiscoveryInvalidator {
                    catalog: Arc::downgrade(&catalog),
                    event_kind: mcpstore::events::types::EventKind::McpPromptsChanged.as_str(),
                    kinds: &[EntryKind::Prompt],
                }),
            )
            .await;
        store
            .event_bus()
            .subscribe(
                mcpstore::events::types::EventKind::McpResourcesChanged.as_str(),
                0,
                Arc::new(DiscoveryInvalidator {
                    catalog: Arc::downgrade(&catalog),
                    event_kind: mcpstore::events::types::EventKind::McpResourcesChanged.as_str(),
                    kinds: &[EntryKind::Resource, EntryKind::ResourceTemplate],
                }),
            )
            .await;

        let mut scope_label = scope_label(&scope);
        if let Some(instance_id) = instance_id {
            scope_label.push_str(&format!(" instance:{instance_id}"));
        }
        if let Some(session_key) = session_key.as_deref() {
            scope_label.push_str(&format!(" session:{session_key}"));
        }

        Ok(Self {
            store,
            scope,
            instance_id,
            session_key,
            scope_label,
            catalog,
            management,
            caller,
            call_log,
            tool_call_budget: super::tools::GATEWAY_TOOL_CALL_BUDGET,
            routing_probe_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            in_flight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            cancellation_generation: Arc::new(
                std::sync::atomic::AtomicU64::new(0),
            ),
        })
    }

    /// Authority snapshot before a native catalog list; discovery rows
    /// publish only when nothing moved during the read.
    async fn discovery_capture(&self) -> Option<DiscoveryCapture> {
        if self.catalog.search_allowed() {
            self.catalog.discovery_capture().await.ok()
        } else {
            None
        }
    }

    /// Publish one discovery column from a page just listed. Session and
    /// instance views are complete by construction; a scope page that skipped
    /// failed instances is partial and never publishes as the catalog.
    async fn publish_discovery(
        &self,
        capture: Option<DiscoveryCapture>,
        kind: DiscoveryKind,
        skipped_instances: usize,
        entries: Vec<Entry>,
    ) {
        if let Some(capture) = capture.filter(|_| skipped_instances == 0) {
            self.catalog
                .publish_discovery(capture, kind.entry_kind(), entries.into())
                .await;
        }
    }

    /// Latest projection issues (down/skipped/degraded) for the panel view.
    pub(crate) fn projection_handle(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<ProjectionIssue>>> {
        Arc::clone(&self.catalog.projection)
    }

    /// Shared catalog handle: the reconciliation tick watches route.toml
    /// through it (daemon-side route writes land there via writeback) and
    /// health observability reads the rebuild counter.
    pub(crate) fn catalog_handle(&self) -> Arc<GatewayCatalog> {
        Arc::clone(&self.catalog)
    }

    /// Caller identity of this mount (`/mcp/<id>`); None on the generic mount.
    pub(crate) fn caller_name(&self) -> Option<String> {
        self.caller.clone()
    }

    fn instructions(&self) -> String {
        let mut instructions = format!(
            "Rust MCPStore server. scope={} tool_count={}",
            self.scope_label,
            self.catalog.current().tools.len()
        );
        if self.catalog.search_allowed() {
            instructions.push_str(
                " Search helpers (search_tools, search_prompt, search_resource) appear on this mount once the kind's visible catalog reaches 10 entries; prompts and resources only after a complete native catalog page was observed.",
            );
        }
        instructions
    }

    /// One of the three search helpers. Dispatch only routes names present in
    /// the served snapshot, so an inactive or suppressed helper never reaches
    /// this path — it falls through to the business unknown-tool route.
    async fn call_search_helper(
        &self,
        helper: &str,
        meta: Option<&rmcp::model::RequestMetaObject>,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, ErrorData> {
        // The helpers search the mount's own view. A call explicitly naming a
        // different business session key targets a surface the helper cannot
        // see — reject instead of silently searching the mount view.
        let (args, session_key) =
            extract_business_session_key(meta, arguments, self.session_key.as_deref());
        if session_key.as_deref() != self.session_key.as_deref() {
            return Err(ErrorData::invalid_params(
                format!(
                    "search helpers only see this mount's own view; session key '{}' is a different surface",
                    session_key.as_deref().unwrap_or_default()
                ),
                None,
            ));
        }
        let Value::Object(args) = args else {
            return Err(ErrorData::invalid_params(
                "search arguments must be an object",
                None,
            ));
        };
        let request = parse_search_arguments(&args)
            .map_err(|error| ErrorData::invalid_params(error, None))?;
        let snapshot = self.catalog.ensure().await;
        let tool_entries = snapshot.tool_entries.clone();
        match helper {
            SEARCH_TOOLS_HELPER => {
                // Tools are always completely known from the snapshot.
                let refs: Vec<&Entry> = tool_entries.iter().collect();
                let hits = rank(&refs, &request.query, request.limit);
                Ok(self.search_answer(&hits, &[]))
            }
            SEARCH_PROMPT_HELPER => {
                if !self
                    .catalog
                    .verify_discovery_rows(&[EntryKind::Prompt])
                    .await
                {
                    return Ok(self.search_answer(&[], &["prompt"]));
                }
                let rows = self.catalog.search_rows();
                match rows.prompts {
                    Some(prompts) => {
                        let refs: Vec<&Entry> = prompts.iter().collect();
                        let hits = rank(&refs, &request.query, request.limit);
                        Ok(self.search_answer(&hits, &[]))
                    }
                    None => Ok(self.search_answer(&[], &["prompt"])),
                }
            }
            SEARCH_RESOURCE_HELPER => {
                let kinds = [EntryKind::Resource, EntryKind::ResourceTemplate];
                if !self.catalog.verify_discovery_rows(&kinds).await {
                    return Ok(self.search_answer(&[], &["resource", "resource_template"]));
                }
                let rows = self.catalog.search_rows();
                match resource_view(&rows) {
                    Some((entries, resources_known, templates_known)) => {
                        let hits = rank(&entries, &request.query, request.limit);
                        let mut unknown_kinds = Vec::new();
                        if !resources_known {
                            unknown_kinds.push("resource");
                        }
                        if !templates_known {
                            unknown_kinds.push("resource_template");
                        }
                        Ok(self.search_answer(&hits, &unknown_kinds))
                    }
                    None => Ok(self.search_answer(&[], &["resource", "resource_template"])),
                }
            }
            other => unreachable!("dispatch only routes the three published helper names: {other}"),
        }
    }

    fn search_answer(&self, hits: &[&Entry], unknown_kinds: &[&str]) -> CallToolResult {
        let mut result = CallToolResult::structured(search_payload(hits, unknown_kinds));
        // The structured payload is authoritative; the text companion renders
        // the hits readably instead of dumping raw JSON.
        result.content = vec![ContentBlock::text(search_text(hits, unknown_kinds))];
        result
    }
}

impl ServerHandler for GatewayServer {
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        // Inclusive gateway: advertise every revision rmcp knows, so the
        // version echoed by the initialize handshake is always accepted again
        // by per-request inline negotiation.
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(requested.supported_by(&self.get_info().capabilities))
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let mut changes = self.catalog.subscribe_tool_list_changes();
        loop {
            tokio::select! {
                _ = context.cancelled() => break,
                changed = changes.changed() => {
                    if changed.is_err() || context.sink().notify_tool_list_changed().await.is_err() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn get_info(&self) -> McpServerConfig {
        McpServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .enable_resources()
                .enable_prompts()
                .build(),
        )
        .with_server_info(Implementation::new("mcpstore", env!("CARGO_PKG_VERSION")))
        .with_instructions(self.instructions())
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, ErrorData>> + '_ {
        async move {
            Ok(ListToolsResult::with_all_items(
                self.catalog.ensure().await.tools.clone(),
            ))
        }
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        let catalog = self.catalog.current();
        catalog
            .bindings
            .get(name)
            .map(|binding| binding.tool.clone())
            .or_else(|| {
                catalog
                    .search_helpers
                    .iter()
                    .find(|tool| tool.name.as_ref() == name)
                    .cloned()
            })
            .or_else(|| self.management.session_state_tools.get(name).cloned())
            .or_else(|| self.management.tool_route_tools.get(name).cloned())
            .or_else(|| self.management.prompt_route_tools.get(name).cloned())
            .or_else(|| self.management.resource_route_tools.get(name).cloned())
            .or_else(|| self.management.openapi_tools.get(name).cloned())
            .or_else(|| self.management.service_tools.get(name).cloned())
            .or_else(|| self.management.kv_tools.get(name).cloned())
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListResourcesResult, ErrorData>> + '_ {
        async move {
            let capture = self.discovery_capture().await;
            let page = DiscoveryKind::Resources.read(self).await?.project()?;
            let resources = deserialize_items::<Resource>(page.payloads, "resource")?;
            self.publish_discovery(
                capture,
                DiscoveryKind::Resources,
                page.skipped_services.len(),
                entries_from_resources(&resources),
            )
            .await;
            Ok(ListResourcesResult::with_all_items(resources))
        }
    }

    fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListResourceTemplatesResult, ErrorData>> + '_
    {
        async move {
            let capture = self.discovery_capture().await;
            let page = DiscoveryKind::Templates.read(self).await?.project()?;
            let templates =
                deserialize_items::<ResourceTemplate>(page.payloads, "resource template")?;
            self.publish_discovery(
                capture,
                DiscoveryKind::Templates,
                page.skipped_services.len(),
                entries_from_templates(&templates),
            )
            .await;
            Ok(ListResourceTemplatesResult::with_all_items(templates))
        }
    }

    fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<ReadResourceResponse, ErrorData>> + '_ {
        let frame_call_id = gateway_frame_call_id(&context);
        let store = Arc::clone(&self.store);
        let scope = self.scope.clone();
        let target_instance_id = self.instance_id;
        let session_key = self.session_key.clone();
        let call_log = Arc::clone(&self.call_log);
        let caller = self.caller.clone();
        async move {
            let mut call = call_log.begin(
                caller.as_deref(),
                GatewayCallKind::Resource,
                &request.uri,
                target_instance_id,
                "",
                frame_call_id.as_deref(),
            );
            let resources = if let Some(session_key) = session_key.as_deref() {
                store.list_resources_in_session(session_key).await
            } else if let Some(instance_id) = target_instance_id {
                store.list_resources_for_instance(instance_id).await
            } else {
                store.list_resources_scoped(&scope).await
            }
            .map_err(map_store_error)?;
            let resources = apply_service_routes(
                resources,
                &service_route_map(&store).await.map_err(map_store_error)?,
            )?;
            let listed = resolve_projected_catalog_uri(&resources, "uri", false, &request.uri);
            let (instance_id, original_uri, service_name, uri_template) = match listed {
                Ok((instance_id, original_uri, service_name)) => {
                    (instance_id, original_uri, service_name, None)
                }
                // Not listed: a concrete URI of a template the mount lists.
                Err(error) if error.code == rmcp::model::ErrorCode::INVALID_PARAMS => {
                    let templates = DiscoveryKind::Templates.read(self).await?;
                    let Some(instance) =
                        resolve_template_instance(&templates.payloads, &request.uri)?
                    else {
                        return Err(error);
                    };
                    (
                        instance.instance_id,
                        instance.uri,
                        instance.service_name,
                        Some(instance.uri_template),
                    )
                }
                Err(error) => return Err(error),
            };
            call.record.instance_id = Some(instance_id);
            call.record.service_name = service_name.clone();
            call.record.upstream_name = Some(original_uri.clone());
            call.record.namespace_applied = request.uri != original_uri;
            call.record.routing_ms = Some(call.started.elapsed().as_millis() as u64);
            call.publish();
            call.set_phase(super::GatewayCallPhase::CallingUpstream);
            let trace = Arc::clone(&call.trace);
            let result = match uri_template {
                Some(template) => {
                    store
                        .read_resource_of_template_scoped_with_trace(
                            instance_id,
                            &template,
                            &original_uri,
                            trace,
                        )
                        .await
                }
                None => store
                    .read_resource_scoped_with_trace(instance_id, &original_uri, trace)
                    .await,
            };
            let error = result.as_ref().err().map(ToString::to_string);
            let code = result
                .as_ref()
                .err()
                .map(|error| error.code().as_str().to_string());
            call.finish(result.is_ok(), error, code);
            deserialize_item::<ReadResourceResult>(
                result.map_err(map_store_error)?,
                "read resource result",
            )
            .map(Into::into)
        }
    }

    fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListPromptsResult, ErrorData>> + '_ {
        async move {
            let capture = self.discovery_capture().await;
            let page = DiscoveryKind::Prompts.read(self).await?.project()?;
            let prompts = deserialize_items::<Prompt>(page.payloads, "prompt")?;
            self.publish_discovery(
                capture,
                DiscoveryKind::Prompts,
                page.skipped_services.len(),
                entries_from_prompts(&prompts),
            )
            .await;
            Ok(ListPromptsResult::with_all_items(prompts))
        }
    }

    fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<GetPromptResponse, ErrorData>> + '_ {
        let frame_call_id = gateway_frame_call_id(&context);
        let store = Arc::clone(&self.store);
        let scope = self.scope.clone();
        let target_instance_id = self.instance_id;
        let session_key = self.session_key.clone();
        let call_log = Arc::clone(&self.call_log);
        let caller = self.caller.clone();
        async move {
            let mut call = call_log.begin(
                caller.as_deref(),
                GatewayCallKind::Prompt,
                &request.name,
                target_instance_id,
                "",
                frame_call_id.as_deref(),
            );
            let arguments = Value::Object(request.arguments.unwrap_or_default());
            let prompts = if let Some(session_key) = session_key.as_deref() {
                store.list_prompts_in_session(session_key).await
            } else if let Some(instance_id) = target_instance_id {
                store.list_prompts_for_instance(instance_id).await
            } else {
                store.list_prompts_scoped(&scope).await
            }
            .map_err(map_store_error)?;
            let prompts = apply_service_routes(
                prompts,
                &service_route_map(&store).await.map_err(map_store_error)?,
            )?;
            let (instance_id, original_name, service_name) =
                resolve_projected_prompt(&prompts, &request.name)?;
            call.record.instance_id = Some(instance_id);
            call.record.service_name = service_name.clone();
            call.record.upstream_name = Some(original_name.clone());
            call.record.namespace_applied = request.name != original_name;
            call.record.routing_ms = Some(call.started.elapsed().as_millis() as u64);
            call.publish();
            call.set_phase(super::GatewayCallPhase::CallingUpstream);
            let result = store
                .get_prompt_scoped_with_trace(
                    instance_id,
                    &original_name,
                    arguments,
                    Arc::clone(&call.trace),
                )
                .await;
            let error = result.as_ref().err().map(ToString::to_string);
            let code = result
                .as_ref()
                .err()
                .map(|error| error.code().as_str().to_string());
            call.finish(result.is_ok(), error, code);
            deserialize_item::<GetPromptResult>(result.map_err(map_store_error)?, "prompt result")
                .map(Into::into)
        }
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<Output = Result<CallToolResponse, ErrorData>> + '_ {
        let frame_call_id = gateway_frame_call_id(&context);
        // Correlation key for a client cancelled notification. rmcp's
        // stateless serving drops those POSTs before any handler runs, so the
        // router intercepts them and signals this id's watch channel. The
        // bare JSON-RPC id is NOT globally unique — two concurrent sessions
        // routinely run the same id — so the registry is scoped by the
        // client's session marker (injected by the cancellation interceptor
        // from the same `Mcp-Session-Id` header the cancel POST carries).
        // A headless POST declares no scope: no notification can ever be
        // attributed to it, so it gets no key and is not cancellable.
        let session_scope = gateway_http_parts(&context)
            .and_then(|parts| {
                parts
                    .extensions
                    .get::<super::transport::GatewayClientSessionMarker>()
            })
            .and_then(|marker| marker.0.clone());
        let request_id_key = session_scope.map(|session_scope| {
            format!(
                "{}\u{1}{}",
                session_scope,
                gateway_request_id_key(&context.id)
            )
        });
        let tool_name = request.name.as_ref().to_string();
        let is_session_state_tool = self
            .management
            .session_state_tools
            .contains_key(tool_name.as_str());
        let is_tool_route_tool = self
            .management
            .tool_route_tools
            .contains_key(tool_name.as_str());
        let is_prompt_override_tool = self
            .management
            .prompt_route_tools
            .contains_key(tool_name.as_str());
        let is_resource_override_tool = self
            .management
            .resource_route_tools
            .contains_key(tool_name.as_str());
        let is_openapi_tool = self
            .management
            .openapi_tools
            .contains_key(tool_name.as_str());
        let is_service_tool = self
            .management
            .service_tools
            .contains_key(tool_name.as_str());
        let is_cache_tool = self.management.kv_tools.contains_key(tool_name.as_str());
        // Search helpers are snapshot-resident, not families: the served
        // snapshot decides whether the name is a helper right now. An
        // inactive helper name falls through to the business unknown-tool
        // route below.
        let search_helper = self
            .catalog
            .current()
            .search_helpers
            .iter()
            .find(|tool| tool.name.as_ref() == tool_name.as_str())
            .map(|tool| tool.name.to_string());
        let store = Arc::clone(&self.store);
        let scope = self.scope.clone();
        let instance_id = self.instance_id;
        let default_session_key = self.session_key.clone();
        let meta = request.meta.clone();
        let arguments = request.arguments.unwrap_or_default();
        let management_tool = is_session_state_tool
            || is_tool_route_tool
            || is_prompt_override_tool
            || is_resource_override_tool
            || is_openapi_tool
            || is_service_tool
            || is_cache_tool
            || search_helper.is_some();
        let management_store = Arc::clone(&store);
        let management_caller = self.caller.clone();
        let management_scope = scope_label(&scope);
        let management_tool_name = tool_name.clone();
        let management_args = management_tool.then(|| Value::Object(arguments.clone()));
        let management_started = std::time::Instant::now();
        async move {
            if is_session_state_tool {
                return call_session_state_tool(
                    &store,
                    &tool_name,
                    meta.as_ref(),
                    arguments,
                    default_session_key.as_deref(),
                )
                .await
                .map(Into::into);
            }
            if is_tool_route_tool {
                return call_tool_route_tool(&store, &tool_name, &scope, instance_id, arguments)
                    .await
                    .map(Into::into);
            }
            if is_prompt_override_tool {
                return call_prompt_route_tool(&store, &tool_name, &scope, instance_id, arguments)
                    .await
                    .map(Into::into);
            }
            if is_resource_override_tool {
                if tool_name.starts_with("mcpstore_resource_template_route_") {
                    return call_resource_template_override_tool(
                        &store,
                        &tool_name,
                        &scope,
                        instance_id,
                        arguments,
                    )
                    .await
                    .map(Into::into);
                }
                return call_resource_route_tool(
                    &store,
                    &tool_name,
                    &scope,
                    instance_id,
                    arguments,
                )
                .await
                .map(Into::into);
            }
            if is_openapi_tool {
                return call_openapi_tool(&store, &tool_name, arguments)
                    .await
                    .map(Into::into);
            }
            if is_service_tool {
                return call_service_tool(&store, &tool_name, &scope, arguments)
                    .await
                    .map(Into::into);
            }
            if is_cache_tool {
                return call_kv_tool(&store, &tool_name, arguments)
                    .await
                    .map(Into::into);
            }
            if let Some(helper) = search_helper.as_deref() {
                return self
                    .call_search_helper(helper, meta.as_ref(), arguments)
                    .await
                    .map(Into::into);
            }

            let mut call = self.call_log.begin(
                self.caller.as_deref(),
                GatewayCallKind::Tool,
                &tool_name,
                self.instance_id,
                "",
                frame_call_id.as_deref(),
            );
            let (args, session_key) = extract_business_session_key(
                meta.as_ref(),
                arguments,
                default_session_key.as_deref(),
            );
            // ONE deadline for the whole logical call: catalog refresh,
            // routing and the dispatched execution all spend the same budget —
            // each phase gets what the phases before it left, none resets it.
            let deadline = tokio::time::Instant::now() + self.tool_call_budget;
            let remaining_budget = move || {
                deadline.saturating_duration_since(tokio::time::Instant::now())
            };
            // Register the call so a cancelled notification can reach it —
            // only ever under a session scope. First in-flight wins per
            // key: a JSON-RPC id carries no disambiguation across
            // concurrent requests, so a concurrent duplicate must not take
            // over the key — it would let this call's cancel abandon the
            // wrong request. The duplicate runs to natural completion and
            // is not cancellable. A headless call (no key at all) is not
            // cancellable either: a notification without a session header
            // names no attributable sender. The guard unregisters on every
            // exit, but only while the entry still belongs to this
            // generation.
            let (cancellation_tx, client_cancelled_rx) = tokio::sync::watch::channel(false);
            let generation = self
                .cancellation_generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let registered = match request_id_key.as_ref() {
                None => None,
                Some(key) => {
                    let mut registry = self
                        .in_flight
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if registry.contains_key(key) {
                        None
                    } else {
                        registry.insert(key.clone(), (cancellation_tx, generation));
                        Some(generation)
                    }
                }
            };
            let client_cancelled_rx = registered.map(|_| client_cancelled_rx);
            let _in_flight_guard = request_id_key.map(|key| ClientCancellationGuard {
                registry: Arc::clone(&self.in_flight),
                key,
                generation: registered,
            });
            // A call naming its own business session key sees a different tool
            // surface than the mount snapshot: resolve live. Otherwise resolve
            // against the mount snapshot; a miss refreshes the snapshot once
            // (override renames and new tools apply on the next call without
            // waiting for an event).
            let resolution = async {
                // Probe seam: the routing segment's own spend, injected by
                // tests so budget attribution and the ledger can be observed
                // dynamically instead of assumed static.
                let routing_probe_delay = std::time::Duration::from_millis(
                    self.routing_probe_delay_ms.load(std::sync::atomic::Ordering::SeqCst),
                );
                if !routing_probe_delay.is_zero() {
                    tokio::time::sleep(routing_probe_delay).await;
                }
                if session_key.as_deref() != self.session_key.as_deref() {
                    match self.catalog.fresh_bindings(session_key.as_deref()).await {
                        Ok(mut bindings) => bindings.remove(tool_name.as_str()).ok_or_else(|| {
                            super::tools::unknown_tool_error(&tool_name, self.instance_id.is_some())
                        }),
                        Err(error) => Err(ErrorData::internal_error(error.to_string(), None)),
                    }
                } else {
                    let snapshot = self.catalog.ensure().await;
                    match snapshot.bindings.get(tool_name.as_str()) {
                        Some(binding) => Ok(binding.clone()),
                        None => {
                            self.catalog.invalidate();
                            let snapshot = self.catalog.ensure().await;
                            snapshot
                                .bindings
                                .get(tool_name.as_str())
                                .cloned()
                                .ok_or_else(|| {
                                    super::tools::unknown_tool_error(
                                        &tool_name,
                                        self.instance_id.is_some(),
                                    )
                                })
                        }
                    }
                }
            };
            // The record carries the FailureCode vocabulary alongside the
            // human text, so per-instance readings can tell a timed-out call
            // from a cancelled one without parsing prose.
            let mut store_code: Option<String> = None;
            let response: Result<CallToolResponse, ErrorData> = async {
                let binding = match tokio::time::timeout(remaining_budget(), resolution).await {
                    // Elapsed: the routing phase alone consumed the shared
                    // budget and nothing was dispatched.
                    Err(_elapsed) => {
                        let error = mcpstore::Error::new(
                            mcpstore::error::FailureCode::CallTimedOut,
                            "gateway tool-call budget expired in the routing phase before the tool was dispatched",
                        );
                        store_code = Some(error.code().as_str().to_string());
                        return Ok(llm_error_result(&error));
                    }
                    Ok(resolved) => resolved?,
                };
                let route = binding.pick_route().clone();
                let routing_ms = call.started.elapsed().as_millis() as u64;
                call.record.instance_id = Some(route.instance_id);
                call.record.service_name = route.service_name.clone();
                call.record.upstream_name = Some(route.tool_name.clone());
                call.record.namespace_applied = route.namespace_applied;
                call.record.name_mapped = route.name_mapped;
                call.record.routing_ms = Some(routing_ms);
                call.publish();
                // The dispatch itself queues: the pool admits through the
                // per-instance call window, so from here until the returned
                // handle the call is parked in the window's bounded wait
                // queue, still attributed to the instance it resolved to.
                call.set_phase(super::GatewayCallPhase::Queued);
                let mut execution_options =
                    McpExecutionOptions::default().with_call_trace(Arc::clone(&call.trace));
                if let Some(caller) = self.caller.clone() {
                    execution_options = execution_options.with_caller(caller);
                }
                if let Some(session_key) = session_key.as_deref() {
                    execution_options = execution_options.with_session_key(session_key);
                }
                // True once the window admitted the call and the dispatch went
                // upstream; lets the expiry and cancellation envelopes name
                // the state they actually abandoned (queued vs dispatched).
                let dispatched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                // The client's cancellation is honored at every point. A
                // cancel that landed before this line is checked outright:
                // nothing was dispatched and nothing will be. After the
                // dispatch the dropped execution handle cancels the in-flight
                // upstream request, so the background work ends bounded and
                // the outcome stays unknown — never reported as revoked.
                // An unregistered duplicate (first-wins contract) has no
                // watch: it can never observe a cancellation and simply
                // runs to natural completion.
                let mut client_cancelled_rx = client_cancelled_rx.clone();
                let already_cancelled = client_cancelled_rx
                    .as_ref()
                    .is_some_and(|rx| *rx.borrow());
                if already_cancelled {
                    // The cancel landed while the call was still queued:
                    // record what routing had already spent, dispatch nothing.
                    call.record.routing_ms = Some(call.started.elapsed().as_millis() as u64);
                    call.publish();
                    let error = mcpstore::Error::new(
                        mcpstore::error::FailureCode::CallCancelled,
                        "client cancelled the request; no upstream call was dispatched",
                    );
                    store_code = Some(error.code().as_str().to_string());
                    return Ok(llm_error_result(&error));
                }
                // The execution phase (queue, dispatch, upstream) spends what
                // the routing phase left of the shared budget; a client
                // cancellation outranks both.
                tokio::select! {
                    biased;
                    outcome = tokio::time::timeout(remaining_budget(), async {
                        let execution = match store
                            .start_tool_execution(
                                route.instance_id,
                                &route.tool_name,
                                args,
                                meta.clone(),
                                execution_options,
                            )
                            .await
                        {
                            Ok(execution) => {
                                // Admitted: the window permit is held and the
                                // dispatch went upstream.
                                dispatched.store(true, std::sync::atomic::Ordering::SeqCst);
                                call.set_phase(super::GatewayCallPhase::CallingUpstream);
                                execution
                            }
                            Err(error) => {
                                store_code = Some(error.code().as_str().to_string());
                                return Ok(llm_error_result(&error));
                            }
                        };
                        let result = match execution.wait().await {
                            Ok(McpToolExecution::Immediate { result }) => result,
                            Ok(McpToolExecution::Task { .. }) => {
                                let error = mcpstore::Error::new(
                                    mcpstore::error::FailureCode::ToolFailed,
                                    "gateway tool call unexpectedly returned a task",
                                );
                                store_code = Some(error.code().as_str().to_string());
                                return Ok(llm_error_result(&error));
                            }
                            Err(error) => {
                                store_code = Some(error.code().as_str().to_string());
                                return Ok(llm_error_result(&error));
                            }
                        };

                        Ok(project_call_result(result))
                    }) => match outcome {
                        Ok(response) => response,
                        Err(_elapsed) => {
                            let error = if dispatched.load(std::sync::atomic::Ordering::SeqCst) {
                                mcpstore::Error::new(
                                    mcpstore::error::FailureCode::CallTimedOut,
                                    format!(
                                        "gateway tool-call budget expired in the execution phase (routing took {routing_ms}ms); the dispatched upstream call was abandoned and its outcome is unknown",
                                    ),
                                )
                            } else {
                                mcpstore::Error::new(
                                    mcpstore::error::FailureCode::CallTimedOut,
                                    format!(
                                        "gateway tool-call budget expired while the call was waiting for an instance slot (routing took {routing_ms}ms); no upstream call was dispatched",
                                    ),
                                )
                            };
                            store_code = Some(error.code().as_str().to_string());
                            Ok(llm_error_result(&error))
                        }
                    },
                    _cancelled = async {
                        let Some(rx) = client_cancelled_rx.as_mut() else {
                            // Unregistered duplicate or headless call: no
                            // cancellation can ever be attributed to this
                            // request, so the arm parks forever.
                            loop {
                                std::future::pending::<()>().await;
                            }
                        };
                        if *rx.borrow_and_update() {
                            return;
                        }
                        loop {
                            // A closed channel carries no cancellation: the
                            // sender lives in the in-flight registry, so
                            // closure means the owning call tore its entry
                            // down. Treating that as a client cancel would
                            // abandon an in-flight call nobody cancelled.
                            if rx.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                            if *rx.borrow_and_update() {
                                return;
                            }
                        }
                    } => {
                        let error = if dispatched.load(std::sync::atomic::Ordering::SeqCst) {
                            mcpstore::Error::new(
                                mcpstore::error::FailureCode::CallCancelled,
                                "client cancelled the request; the dispatched upstream call was abandoned and its outcome is unknown",
                            )
                        } else {
                            mcpstore::Error::new(
                                mcpstore::error::FailureCode::CallCancelled,
                                "client cancelled the request; the call was abandoned while waiting for an instance slot and no upstream call was dispatched",
                            )
                        };
                        store_code = Some(error.code().as_str().to_string());
                        Ok(llm_error_result(&error))
                    }
                }
            }
            .await;
            let success = match &response {
                Ok(CallToolResponse::Complete(result)) => result.is_error != Some(true),
                _ => false,
            };
            let error = if success {
                None
            } else {
                match &response {
                    Ok(CallToolResponse::Complete(result)) => result
                        .content
                        .iter()
                        .find_map(|item| item.as_text().map(|text| text.text.to_string())),
                    Err(error) => Some(error.to_string()),
                    _ => None,
                }
            };
            call.finish(success, error, store_code);
            if management_tool {
                record_management_call(
                    &management_store,
                    management_caller.as_deref(),
                    &management_scope,
                    &management_tool_name,
                    management_args,
                    management_started.elapsed(),
                    &response,
                );
            }
            response
        }
    }
}

/// `store` or `agent:<id>`: the scope as the gateway labels it in telemetry.
pub(super) fn scope_label(scope: &mcpstore::ScopeRef) -> String {
    match scope {
        mcpstore::ScopeRef::Store => "store".to_string(),
        mcpstore::ScopeRef::Agent { agent_id } => format!("agent:{agent_id}"),
    }
}

/// Gateway management tools (session-state/override/openapi/service/kv/search)
/// execute store methods directly instead of the business execution funnel, so
/// they are audited here. One record per management call, full args and result.
fn record_management_call(
    store: &MCPStore,
    caller: Option<&str>,
    scope: &str,
    tool_name: &str,
    args: Option<Value>,
    duration: std::time::Duration,
    response: &Result<CallToolResponse, ErrorData>,
) {
    let Some(telemetry) = store.telemetry() else {
        return;
    };
    let mut record = mcpstore::telemetry::RequestRecord::new("management", tool_name);
    record.duration_ms = duration.as_millis() as i64;
    record.caller = caller.map(str::to_string);
    record.scope = Some(scope.to_string());
    record.args_json = args.map(|args| args.to_string());
    match response {
        Ok(CallToolResponse::Complete(result)) => {
            record.success = result.is_error != Some(true);
            record.result_json = serde_json::to_string(result).ok();
        }
        Ok(_) => {
            record.success = false;
        }
        Err(error) => {
            record.success = false;
            record.error_summary = Some(error.to_string());
        }
    }
    telemetry.record(record);
}

/// A completed tool call as the gateway answers it: the result as it came
/// — content kinds, `isError`, structured content and `_meta` untouched, so a
/// lazy sign-in refusal (`mcp/www_authenticate`) still reads as one.
pub(super) fn project_call_result(result: mcpstore::ToolCallResult) -> CallToolResponse {
    let mut content = Vec::with_capacity(result.content.len());
    for item in result.content {
        match item {
            ContentItem::Text { text, .. } => {
                content.push(ContentBlock::text(text));
            }
            ContentItem::Image {
                data, mime_type, ..
            } => {
                content.push(ContentBlock::image(data, mime_type));
            }
            ContentItem::Audio {
                data, mime_type, ..
            } => {
                content.push(ContentBlock::audio(data, mime_type));
            }
            ContentItem::Resource { resource, .. } => {
                content.push(match serde_json::from_value::<ResourceContents>(resource) {
                    Ok(resource) => ContentBlock::resource(resource),
                    Err(error) => {
                        ContentBlock::text(format!("Failed to decode resource content: {error}"))
                    }
                });
            }
            ContentItem::ResourceLink { resource, .. } => {
                content.push(match serde_json::from_value::<Resource>(resource) {
                    Ok(resource) => ContentBlock::resource_link(resource),
                    Err(error) => {
                        ContentBlock::text(format!("Failed to decode resource link: {error}"))
                    }
                });
            }
        }
    }

    let mut call_result = if result.is_error {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    };
    call_result.structured_content = result.structured_content;
    call_result.meta = result.meta.map(rmcp::model::MetaObject);
    CallToolResponse::Complete(call_result)
}

/// LLM-facing tool failure: `isError: true` plus one text block carrying the
/// structured failure payload (code/message/hint/retryable).
pub(super) fn llm_error_result(error: &mcpstore::Error) -> CallToolResponse {
    let code = error.code();
    let mut payload = serde_json::Map::new();
    payload.insert("code".into(), json!(code.as_str()));
    payload.insert("message".into(), json!(error.message()));
    payload.insert("retryable".into(), json!(error.retryable()));
    if let Some(hint) = super::tools::agent_hint(code).or(code.hint()) {
        payload.insert("hint".into(), json!(hint));
    }
    CallToolResponse::Complete(CallToolResult::error(vec![ContentBlock::text(
        Value::Object(payload).to_string(),
    )]))
}

/// Whether a tool's error result is the gateway's own envelope for a call it
/// stopped waiting for (`CallTimedOut`): the tool may still be running, and
/// nothing in the answer says whether it was carried out.
pub(crate) fn call_left_pending(result: &Value) -> bool {
    let Some([block]) = result["content"].as_array().map(Vec::as_slice) else {
        return false;
    };
    if result["isError"] != Value::Bool(true) || block["type"] != "text" {
        return false;
    }
    match serde_json::from_str::<Value>(block["text"].as_str().unwrap_or_default()) {
        Ok(envelope) if envelope["message"].is_string() && envelope["retryable"].is_boolean() => {
            envelope["code"] == mcpstore::error::FailureCode::CallTimedOut.as_str()
        }
        _ => false,
    }
}
