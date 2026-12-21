#[cfg(test)]
mod tests {
    use super::super::catalog::*;
    use super::super::tools::*;
    use super::super::transport::normalize_http_path;
    use super::super::*;
    use mcpstore::{events::types::EventKind, JsonStoreConfig, ServiceInstanceKey, StoreOptions};
    use rmcp::{
        model::{ProtocolVersion, ServerNotification, SubscriptionFilter},
        service::ClientLifecycleMode,
        ClientHandler, ServiceExt,
    };

    #[derive(Clone, Default)]
    struct NotificationClient;

    impl ClientHandler for NotificationClient {}

    #[test]
    fn launch_descriptor_reports_the_http_url() {
        let descriptor = GatewayOptions {
            scope: ScopeRef::Agent {
                agent_id: "coding".into(),
            },
            host: "127.0.0.1".into(),
            port: 19000,
            path: "/mcp".into(),
            ..Default::default()
        }
        .launch_descriptor();
        assert_eq!(descriptor.url, "http://127.0.0.1:19000/mcp");
    }

    #[tokio::test]
    async fn gateway_server_notifies_only_when_its_published_tool_list_changes() {
        let store = MCPStore::setup_with_options(StoreOptions {
            store: Some(JsonStoreConfig::memory()),
            ..StoreOptions::default()
        })
        .unwrap();
        let server = GatewayServer {
            store: Arc::clone(&store),
            scope: ScopeRef::Store,
            instance_id: None,
            session_key: None,
            scope_label: "store".to_string(),
            catalog: GatewayCatalog::blank(
                Arc::clone(&store),
                ScopeRef::Store,
                None,
                None,
            ),
            management: Arc::new(GatewayManagementTools::default()),
            caller: None,
            call_log: GatewayCallLog::new(),
            tool_call_budget: super::super::tools::GATEWAY_TOOL_CALL_BUDGET,
            routing_probe_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            in_flight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            cancellation_generation: Arc::new(
                std::sync::atomic::AtomicU64::new(0),
            ),
        };
        let catalog = server.catalog_handle();
        Arc::make_mut(&mut catalog.snapshot.write().unwrap()).tools.push(Tool::new(
            "stale", "stale tool", Arc::new(Map::new()),
        ));
        let client_handler = NotificationClient::default();
        let (server_transport, client_transport) = tokio::io::duplex(16 * 1024);
        let server_start =
            tokio::spawn(async move { server.serve(server_transport).await.unwrap() });
        let client = rmcp::service::serve_client_with_lifecycle(
            client_handler,
            client_transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .unwrap();

        let mut subscription = client
            .listen(SubscriptionFilter::builder().tools_list_changed().build())
            .await
            .unwrap();
        let server = server_start.await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        catalog.refresh_projection().await;
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(1), subscription.next())
                .await
                .unwrap()
                .unwrap(),
            Some(ServerNotification::ToolListChangedNotification(_))
        ));

        catalog.refresh_projection().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), subscription.next())
                .await
                .is_err()
        );

        subscription.cancel().await.unwrap();
        client.cancel().await.unwrap();
        server.cancel().await.unwrap();
    }

    /// A tool projection refresh landing while a native catalog list is in
    /// flight (the watcher sees a service reach Running right after a client
    /// starts listing) must not drop the completed page: nothing lists it
    /// again, so its search helper would stay off for the whole session.
    #[tokio::test]
    async fn discovery_rows_survive_a_tool_projection_refresh() {
        let store = MCPStore::setup_with_options(StoreOptions {
            store: Some(JsonStoreConfig::memory()),
            ..StoreOptions::default()
        })
        .unwrap();
        let catalog = GatewayCatalog::blank(Arc::clone(&store), ScopeRef::Store, None, None);
        let capture = catalog.discovery_capture().await.unwrap();
        catalog.refresh_projection().await;
        catalog
            .publish_discovery(capture, EntryKind::Resource, Vec::new().into())
            .await;
        let rows = catalog.search_rows();
        assert!(rows.resources.is_some(), "the completed page was dropped");
    }

    /// Membership shapes the projection: a page captured before a service
    /// was added is not the catalog of the mount that serves it.
    #[tokio::test]
    async fn discovery_rows_are_dropped_when_the_authority_moves() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let store_path = std::env::temp_dir().join(format!("gateway-discovery-{nanos}.json"));
        std::fs::write(&store_path, b"{}").unwrap();
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(store_path.to_string_lossy().into_owned()),
            store: Some(JsonStoreConfig::memory()),
            namespace: Some(format!("gateway-discovery-{nanos}")),
            ..StoreOptions::default()
        })
        .unwrap();
        let catalog = GatewayCatalog::blank(Arc::clone(&store), ScopeRef::Store, None, None);
        let capture = catalog.discovery_capture().await.unwrap();
        store
            .add_service(
                "late",
                mcpstore::ServerConfig {
                    command: Some("mcpstore-no-such-binary-xyz".to_string()),
                    ..mcpstore::ServerConfig::default()
                },
            )
            .await
            .unwrap();
        catalog
            .publish_discovery(capture, EntryKind::Resource, Vec::new().into())
            .await;
        let rows = catalog.search_rows();
        assert!(rows.resources.is_none(), "a page of the previous membership was kept");
        std::fs::remove_file(&store_path).ok();
    }

    #[test]
    fn duplicate_prompt_names_are_stably_projected_and_routed() {
        let first = ServiceInstanceKey::new("first service", ScopeRef::Store).instance_id();
        let second = ServiceInstanceKey::new("second", ScopeRef::Store).instance_id();
        let prompts = vec![
            serde_json::json!({
                "name": "review",
                "service_name": "first service",
                "instance_id": first,
            }),
            serde_json::json!({
                "name": "review",
                "service_name": "second",
                "instance_id": second,
            }),
        ];

        let projected = project_prompt_names(prompts.clone()).unwrap();
        let first_name = projected[0]["name"].as_str().unwrap();
        assert_eq!(first_name, format!("first-service__{first}__review"));
        assert_eq!(
            resolve_projected_prompt(&prompts, first_name).unwrap(),
            (first, "review".to_string(), "first service".to_string())
        );
    }

    #[test]
    fn resource_and_template_uris_are_stably_projected_and_routed() {
        let instance_id = ServiceInstanceKey::new("docs service", ScopeRef::Store).instance_id();
        let resource = serde_json::json!({
            "uri": "fixture://docs/readme",
            "service_name": "docs service",
            "instance_id": instance_id,
        });
        let template = serde_json::json!({
            "uri_template": "fixture://docs/{name}",
            "service_name": "docs service",
            "instance_id": instance_id,
        });

        let projected_resource =
            project_catalog_uris(vec![resource.clone()], "uri", false).unwrap();
        let projected_resource_uri = projected_resource[0]["uri"].as_str().unwrap();
        assert_eq!(
            resolve_projected_catalog_uri(&[resource], "uri", false, projected_resource_uri)
                .unwrap(),
            (
                instance_id,
                "fixture://docs/readme".to_string(),
                "docs service".to_string()
            )
        );

        let projected_template =
            project_catalog_uris(vec![template.clone()], "uri_template", true).unwrap();
        let projected_template_uri = projected_template[0]["uri_template"].as_str().unwrap();
        assert!(projected_template_uri.contains("/template/"));
        assert_eq!(
            resolve_projected_catalog_uri(
                &[template],
                "uri_template",
                true,
                projected_template_uri,
            )
            .unwrap(),
            (
                instance_id,
                "fixture://docs/{name}".to_string(),
                "docs service".to_string()
            )
        );
    }

    #[test]
    fn structured_scope_argument_has_no_name_fallback() {
        let store = Map::from_iter([("scope".to_string(), serde_json::json!({"type": "store"}))]);
        assert_eq!(
            required_scope_argument(&store).expect("store scope"),
            ScopeRef::Store
        );

        let agent = Map::from_iter([(
            "scope".to_string(),
            serde_json::json!({"type": "agent", "agent_id": "agent-a"}),
        )]);
        assert_eq!(
            required_scope_argument(&agent).expect("agent scope"),
            ScopeRef::Agent {
                agent_id: "agent-a".to_string()
            }
        );

        let legacy = Map::from_iter([("scope".to_string(), Value::String("agent-a".to_string()))]);
        assert!(required_scope_argument(&legacy).is_err());
    }

    #[test]
    fn runtime_schema_requires_instance_id() {
        for schema in [instance_id_schema(), service_wait_schema()] {
            assert_eq!(
                schema.get("required"),
                Some(&serde_json::json!(["instance_id"]))
            );
            assert!(schema["properties"].get("name").is_none());
            assert!(schema["properties"].get("service_name").is_none());
        }

        let service_tools = build_service_tools();
        let check_tool = service_tools
            .get(SERVICE_CHECK_TOOL)
            .expect("instance check tool");
        assert_eq!(
            check_tool.input_schema.get("required"),
            Some(&serde_json::json!(["instance_id"]))
        );
    }

    #[test]
    fn config_schema_requires_service_name_and_scope() {
        for schema in [
            service_scope_schema(),
            service_add_schema(),
            service_scope_descriptor_schema(),
        ] {
            let required = schema["required"]
                .as_array()
                .expect("required fields must be an array");
            assert!(required.contains(&Value::String("service_name".to_string())));
            assert!(required.contains(&Value::String("scope".to_string())));
            assert!(schema["properties"].get("instance_id").is_none());
        }
    }

    #[test]
    fn component_override_schemas_match_component_fields() {
        let tool = tool_route_schema(&[]);
        assert!(tool["properties"].get("arguments").is_some());
        assert!(tool["properties"].get("safety_policy").is_some());
        assert!(tool["properties"].get("meta").is_some());

        let prompt = build_prompt_route_tools();
        let prompt_schema = &prompt[PROMPT_ROUTE_SET_TOOL].input_schema;
        assert!(prompt_schema["properties"].get("mime_type").is_none());
        assert!(prompt_schema["properties"].get("arguments").is_none());

        for tools in [
            build_resource_route_tools(),
            build_resource_template_route_tools(),
        ] {
            let schema = &tools.values().next().expect("override tool").input_schema;
            assert!(schema["properties"].get("mime_type").is_some());
            assert_eq!(schema["additionalProperties"], Value::Bool(false));
        }
    }

    #[test]
    fn http_path_normalization_is_stable() {
        assert_eq!(normalize_http_path(""), "/mcp");
        assert_eq!(normalize_http_path("custom/"), "/custom");
        assert_eq!(normalize_http_path("/custom/"), "/custom");
    }

    #[test]
    fn service_routes_filter_and_rename_catalog_payloads() {
        use mcpstore::{RouteFields, ServiceRouteRule};
        let first = ServiceInstanceKey::new("github", ScopeRef::Store).instance_id();
        let second = ServiceInstanceKey::new("docs", ScopeRef::Store).instance_id();
        let disabled = ServiceInstanceKey::new("secret", ScopeRef::Store).instance_id();

        let rule = |instance_id, name: &str, display: Option<&str>, enabled: Option<bool>| {
            ServiceRouteRule {
                instance_id,
                service_name: name.to_string(),
                scope: ScopeRef::Store,
                common: RouteFields {
                    display_name: display.map(str::to_string),
                    enabled,
                    ..Default::default()
                },
                updated_at: 0,
                version: 1,
            }
        };
        let overrides = HashMap::from([
            (first, rule(first, "github", Some("Git 工具"), None)),
            (disabled, rule(disabled, "secret", None, Some(false))),
        ]);

        let payloads = vec![
            serde_json::json!({"name": "create_issue", "instance_id": first, "service_name": "github"}),
            serde_json::json!({"name": "read", "instance_id": second, "service_name": "docs"}),
            serde_json::json!({"name": "leak", "instance_id": disabled, "service_name": "secret"}),
        ];
        let projected = apply_service_routes(payloads, &overrides).unwrap();
        assert_eq!(projected.len(), 2);
        assert_eq!(
            projected[0]["service_name"].as_str(),
            Some("Git 工具"),
            "overridden service exposes its display name"
        );
        assert_eq!(
            projected[0]["real_service_name"].as_str(),
            Some("github"),
            "real name kept aside for observability joins"
        );
        assert_eq!(
            projected[1]["service_name"].as_str(),
            Some("docs"),
            "unoverridden service passes through unchanged"
        );
        assert!(
            !projected.iter().any(|payload| payload["name"] == "leak"),
            "disabled service must vanish from the catalog"
        );
    }

    #[test]
    fn exposed_tool_name_collision_suffix() {
        let mut taken = HashMap::new();
        assert_eq!(exposed_tool_name("srv", "echo", &mut taken), "srv__echo");
        assert_eq!(exposed_tool_name("srv", "echo", &mut taken), "srv__echo_2");
        assert_eq!(exposed_tool_name("srv", "echo", &mut taken), "srv__echo_3");
        assert_eq!(
            exposed_tool_name("other", "echo", &mut taken),
            "other__echo"
        );
    }

    #[test]
    fn truncate_tool_name_respects_utf8_boundaries() {
        assert_eq!(truncate_tool_name("abc", 10), "abc");
        assert_eq!(truncate_tool_name("abcdef", 3), "abc");
        // 4-byte emoji just past the cut: must back off to the previous boundary, not panic/mangle.
        let name = "ab🙂cd";
        let truncated = truncate_tool_name(name, 3);
        assert!(name.is_char_boundary(truncated.len()));
        assert_eq!(truncated, "ab");
    }

    #[test]
    fn service_namespace_replaces_unsafe_chars_with_hyphen() {
        assert_eq!(service_namespace("first service"), "first-service");
        assert_eq!(service_namespace("a_b-c9"), "a_b-c9");
    }

    /// Inclusive gateway contract: bare legacy callers (no headers, no _meta),
    /// callers naming the negotiated 2025-11-25 per request, and initialize
    /// handshakes all succeed against the same stateless router. Regression
    /// for the handshake/per-request version contradiction.
    #[tokio::test]
    async fn gateway_serves_bare_and_negotiated_version_requests() {
        let store = MCPStore::setup_with_options(StoreOptions {
            store: Some(JsonStoreConfig::memory()),
            ..StoreOptions::default()
        })
        .unwrap();
        let server = GatewayServer {
            store: Arc::clone(&store),
            scope: ScopeRef::Store,
            instance_id: None,
            session_key: None,
            scope_label: "store".to_string(),
            catalog: GatewayCatalog::blank(Arc::clone(&store), ScopeRef::Store, None, None),
            management: Arc::new(GatewayManagementTools::default()),
            caller: None,
            call_log: GatewayCallLog::new(),
            tool_call_budget: super::super::tools::GATEWAY_TOOL_CALL_BUDGET,
            routing_probe_delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            in_flight: Arc::new(std::sync::Mutex::new(HashMap::new())),
            cancellation_generation: Arc::new(
                std::sync::atomic::AtomicU64::new(0),
            ),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = super::super::transport::streamable_http_router(server, "/mcp");
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/mcp");

        // Initialize at a legacy revision, with curl's default Accept: the
        // handshake must echo the requested version back.
        let initialize = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "clientInfo": { "name": "curl", "version": "0" },
                "capabilities": {}
            }
        });
        let response = client
            .post(&url)
            .header("Accept", "*/*")
            .json(&initialize)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(body["result"]["protocolVersion"], "2025-11-25");

        // Bare request: no MCP-Protocol-Version header, no _meta, curl Accept.
        let bare = serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let response = client
            .post(&url)
            .header("Accept", "*/*")
            .json(&bare)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.unwrap();
        assert!(
            body["result"]["tools"].is_array(),
            "bare tools/list failed: {body}"
        );

        // Per-request inline version naming the negotiated revision (P0-1).
        let versioned = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": {
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2025-11-25" }
            }
        });
        let response = client.post(&url).json(&versioned).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.unwrap();
        assert!(
            body["result"]["tools"].is_array(),
            "versioned tools/list failed: {body}"
        );
    }

    #[test]
    fn call_ended_without_terminal_response_is_recorded_cancelled() {
        let log = GatewayCallLog::new();
        let mut call = log.begin(None, GatewayCallKind::Tool, "demo__slow", None, "", None);
        let call_id = call.record.call_id.clone();
        call.set_phase(GatewayCallPhase::CallingUpstream);
        // The handler future is cancelled before any answer: dropping the
        // guard must leave a failed terminal with the cancel vocabulary.
        drop(call);
        let records = log.snapshot_after(0);
        let record = records
            .iter()
            .find(|record| record.call_id == call_id)
            .expect("dropped call still publishes a record");
        assert_eq!(record.phase, GatewayCallPhase::Failed);
        assert_eq!(record.error_code.as_deref(), Some("call_cancelled"));
    }

    #[test]
    fn call_log_collapses_phases_and_supports_incremental_reads() {
        let log = GatewayCallLog::new();
        let mut call = log.begin(None, GatewayCallKind::Tool, "demo__echo", None, "", None);
        let call_id = call.record.call_id.clone();
        let routing_seq = log.latest_seq();
        call.set_phase(GatewayCallPhase::CallingUpstream);
        call.finish(true, None, None);

        let records = log.snapshot_after(0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].call_id, call_id);
        assert_eq!(records[0].phase, GatewayCallPhase::Succeeded);
        assert!(records[0].success);
        assert!(records[0].seq > routing_seq);
        assert_eq!(log.snapshot_after(routing_seq), records);
        assert!(log.snapshot_after(log.latest_seq()).is_empty());
    }

    #[test]
    fn dropped_call_publishes_failed_terminal_state() {
        let log = GatewayCallLog::new();
        let call_id = {
            let mut call = log.begin(None, GatewayCallKind::Tool, "demo__cancel", None, "", None);
            call.set_phase(GatewayCallPhase::CallingUpstream);
            call.record.call_id.clone()
        };

        let records = log.snapshot_after(0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].call_id, call_id);
        assert_eq!(records[0].phase, GatewayCallPhase::Failed);
        assert!(!records[0].success);
        assert_eq!(
            records[0].error.as_deref(),
            Some("Call ended before a terminal response was recorded")
        );
    }

    #[test]
    fn call_log_capacity_counts_calls_not_phase_updates() {
        let mut config = mcpstore::config::GatewayCallsConfig::default();
        config.memory_capacity = 8;
        let log = GatewayCallLog::from_saved(Vec::new(), None, config);
        for index in 0..11 {
            let mut call = log.begin(
                None,
                GatewayCallKind::Tool,
                &format!("demo__call_{index}"),
                None,
                "",
                None,
            );
            call.set_phase(GatewayCallPhase::CallingUpstream);
            call.finish(true, None, None);
        }

        let records = log.snapshot_after(0);
        assert_eq!(records.len(), 8);
        assert_eq!(records.first().unwrap().name, "demo__call_3");
        assert_eq!(records.last().unwrap().name, "demo__call_10");
    }

    #[test]
    fn restart_marks_restored_active_call_as_interrupted() {
        let path = std::env::temp_dir().join(format!(
            "mcpstore-gateway-restart-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let seed = GatewayCallLog::new();
        let mut saved = seed.new_record(None, GatewayCallKind::Tool, "demo__active", None, "");
        saved.phase = GatewayCallPhase::CallingUpstream;
        saved.seq = 7;
        let call_id = saved.call_id.clone();
        let (history, _) = super::super::history::GatewayCallHistory::open(
            &path,
            &mcpstore::config::GatewayCallsConfig::default(),
        )
        .unwrap();
        history.save(saved);
        history.flush();
        drop(history);

        let log =
            GatewayCallLog::open(&path, &mcpstore::config::GatewayCallsConfig::default()).unwrap();
        let records = log.snapshot_after(0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].call_id, call_id);
        assert_eq!(records[0].phase, GatewayCallPhase::Failed);
        assert_eq!(
            records[0].error.as_deref(),
            Some("Gateway restarted before this call completed")
        );
        assert!(records[0].seq > 7);
        log.history.as_ref().unwrap().flush();
        drop(log);

        let reopened =
            GatewayCallLog::open(&path, &mcpstore::config::GatewayCallsConfig::default()).unwrap();
        assert_eq!(reopened.snapshot_after(0), records);
        reopened.history.as_ref().unwrap().flush();
        drop(reopened);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("db-wal")).ok();
        std::fs::remove_file(path.with_extension("db-shm")).ok();
    }

    /// Reading the durable log while the gateway is stopped must show an
    /// interrupted call as failed, yet leave the stored snapshot and its seq
    /// alone so the next boot still owns the real repair.
    #[test]
    fn stopped_read_reports_interrupted_call_failed_without_rewriting_it() {
        let path = std::env::temp_dir().join(format!(
            "mcpstore-gateway-stopped-read-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = mcpstore::config::GatewayCallsConfig::default();
        let seed = GatewayCallLog::new();
        let mut saved = seed.new_record(None, GatewayCallKind::Tool, "demo__active", None, "");
        saved.phase = GatewayCallPhase::CallingUpstream;
        saved.seq = 7;
        let call_id = saved.call_id.clone();
        let (history, _) = super::super::history::GatewayCallHistory::open(&path, &config).unwrap();
        history.save(saved);
        history.flush();
        drop(history);

        let (latest, records) = GatewayCallLog::load_persisted(&path, &config, 0).unwrap();
        assert_eq!(latest, 7);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].call_id, call_id);
        assert_eq!(records[0].phase, GatewayCallPhase::Failed);
        assert!(!records[0].success);
        assert_eq!(
            records[0].error.as_deref(),
            Some("Gateway stopped before this call completed")
        );
        // The stored seq is untouched, so a later boot re-seqs from the same base.
        assert_eq!(records[0].seq, 7);

        let stored: String = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.query_row(
                "SELECT record_json FROM gateway_calls WHERE call_id = ?1",
                [&call_id],
                |row| row.get(0),
            )
            .unwrap()
        };
        let stored: GatewayCallRecord = serde_json::from_str(&stored).unwrap();
        assert_eq!(stored.phase, GatewayCallPhase::CallingUpstream);
        assert_eq!(stored.seq, 7);

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("db-wal")).ok();
        std::fs::remove_file(path.with_extension("db-shm")).ok();
    }

    #[test]
    fn disabled_call_capture_keeps_old_history_without_publishing_new_calls() {
        let path = std::env::temp_dir().join(format!(
            "mcpstore-gateway-disabled-calls-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let seed =
            GatewayCallLog::open(&path, &mcpstore::config::GatewayCallsConfig::default()).unwrap();
        seed.record(
            Some("old"),
            GatewayCallKind::Tool,
            "old__call",
            ServiceInstanceKey::new("demo", ScopeRef::Store).instance_id(),
            "demo",
            std::time::Duration::from_millis(1),
            true,
        );
        seed.history.as_ref().unwrap().flush();
        drop(seed);

        let mut config = mcpstore::config::GatewayCallsConfig::default();
        config.enabled = false;
        let log = GatewayCallLog::open(&path, &config).unwrap();
        log.record(
            Some("new"),
            GatewayCallKind::Tool,
            "new__call",
            ServiceInstanceKey::new("demo", ScopeRef::Store).instance_id(),
            "demo",
            std::time::Duration::from_millis(1),
            true,
        );
        let records = log.snapshot_after(0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "old__call");
        drop(log);
        let reopened = GatewayCallLog::open(&path, &config).unwrap();
        assert_eq!(reopened.snapshot_after(0), records);
        drop(reopened);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn disabled_persistence_keeps_calls_in_memory_only() {
        let path = std::env::temp_dir().join(format!(
            "mcpstore-gateway-memory-calls-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut config = mcpstore::config::GatewayCallsConfig::default();
        config.persist = false;
        let log = GatewayCallLog::open(&path, &config).unwrap();
        let call = log.begin(None, GatewayCallKind::Tool, "memory__call", None, "", None);
        let call_id = call.record.call_id.clone();
        call.finish(true, None, None);
        assert_eq!(log.snapshot_after(0).len(), 1);
        assert_eq!(log.snapshot_after(0)[0].call_id, call_id);
        drop(log);

        let reopened = GatewayCallLog::open(&path, &config).unwrap();
        assert!(reopened.snapshot_after(0).is_empty());
        drop(reopened);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn call_records_carry_caller_and_service_name() {
        let instance_id = ServiceInstanceKey::new("demo", ScopeRef::Store).instance_id();
        let log = GatewayCallLog::new();
        log.record(
            Some("claude"),
            GatewayCallKind::Tool,
            "demo__echo",
            instance_id,
            "demo",
            std::time::Duration::from_millis(3),
            false,
        );

        let records = log.snapshot_after(0);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].caller.as_deref(), Some("claude"));
        assert_eq!(records[0].service_name, "demo");
        assert_eq!(records[0].name, "demo__echo");
        assert_eq!(records[0].kind, GatewayCallKind::Tool);
        assert!(!records[0].success);
        assert_eq!(records[0].duration_ms, 3);
    }

    #[test]
    fn projection_classify_isolates_defects_without_touching_healthy_tools() {
        use super::super::transport::{classify_tool_payloads, DownService};
        use std::collections::HashMap as StdHashMap;

        let healthy_instance = ServiceInstanceKey::new("svc", ScopeRef::Store).instance_id();
        let down_instance = ServiceInstanceKey::new("dead", ScopeRef::Store).instance_id();
        let tool = |name: &str, instance_id: &str, service_name: &str| {
            serde_json::json!({
                "name": name,
                "tool_name": name,
                "instance_id": instance_id,
                "service_name": service_name,
                "input_schema": {"type": "object", "properties": {}},
                "description": format!("{name} tool")
            })
        };
        let healthy_id = healthy_instance.to_string();
        let down_id = down_instance.to_string();
        let payloads = vec![
            tool("healthy", &healthy_id, "svc"),
            // Missing name entirely.
            serde_json::json!({
                "tool_name": "broken",
                "instance_id": healthy_id,
                "service_name": "svc",
                "input_schema": {"type": "object"}
            }),
            // Missing tool_name.
            {
                let mut value = tool("no-canonical", &healthy_id, "svc");
                value["tool_name"] = serde_json::Value::Null;
                value
            },
            // Missing schema.
            {
                let mut value = tool("no-schema", &healthy_id, "svc");
                value["input_schema"] = serde_json::Value::Null;
                value
            },
            // Belongs to a down service.
            tool("dead-tool", &down_id, "dead"),
        ];

        let mut down = StdHashMap::new();
        down.insert(
            down_instance,
            DownService {
                service_name: "dead".to_string(),
                reason: "spawn failed".to_string(),
            },
        );

        let (parsed, issues) = classify_tool_payloads(&payloads, &down);

        let exposed: Vec<&str> = parsed
            .iter()
            .map(|(_, _, name, _, _, _)| name.as_str())
            .collect();
        assert_eq!(exposed, ["healthy", "no-schema"]);
        let degraded: Vec<&str> = parsed
            .iter()
            .filter(|(_, _, _, _, _, schema)| schema.is_none())
            .map(|(_, _, name, _, _, _)| name.as_str())
            .collect();
        assert_eq!(degraded, ["no-schema"]);

        assert!(matches!(
            issues.first(),
            Some(ProjectionIssue::Down { service, .. }) if service == "dead"
        ));
        assert!(issues
            .iter()
            .any(|issue| matches!(issue, ProjectionIssue::SkippedTool { tool: None, .. })));
        assert!(issues.iter().any(|issue| matches!(
            issue,
            ProjectionIssue::SkippedTool { tool: Some(name), .. } if name == "no-canonical"
        )));
        assert!(issues.iter().any(|issue| matches!(
            issue,
            ProjectionIssue::DegradedTool { service, tool } if service == "svc" && tool == "no-schema"
        )));
    }

    #[tokio::test]
    async fn gateway_build_reads_disconnected_state_without_connecting() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let store_path = std::env::temp_dir().join(format!("gateway-down-{nanos}.json"));
        std::fs::write(&store_path, b"{}").unwrap();
        let store = Arc::new(
            MCPStore::setup_with_options(mcpstore::StoreOptions {
                config_path: Some(store_path.to_string_lossy().into_owned()),
                store: Some(JsonStoreConfig::memory()),
                namespace: Some(format!("gateway-down-{nanos}")),
                ..mcpstore::StoreOptions::default()
            })
            .unwrap(),
        );
        store
            .add_service(
                "ghost",
                mcpstore::ServerConfig {
                    command: Some("mcpstore-no-such-binary-xyz".to_string()),
                    ..mcpstore::ServerConfig::default()
                },
            )
            .await
            .unwrap();

        let options = GatewayOptions {
            scope: ScopeRef::Store,
            ..Default::default()
        };
        let instance_id = ServiceInstanceKey::new("ghost", ScopeRef::Store).instance_id();
        let before = store.service_state_entry(instance_id).await.unwrap();
        let server =
            GatewayServer::from_store(Arc::clone(&store), &options, None, GatewayCallLog::new())
                .await
                .expect("mount must project the current disconnected state");

        {
            let projection = server.projection_handle();
            let projection = projection.lock().unwrap();
            assert!(projection.iter().any(|issue| matches!(
                issue,
                ProjectionIssue::Down { service, .. } if service == "ghost"
            )));
        }
        let after = store.service_state_entry(instance_id).await.unwrap();
        assert_eq!(
            after, before,
            "gateway startup must not mutate service state"
        );
        let _ = std::fs::remove_file(store_path);
    }

    #[test]
    fn gateway_errors_carry_agent_actionable_guidance() {
        use mcpstore::error::FailureCode;

        let error = mcpstore::Error::new(FailureCode::ServiceNotFound, "missing");
        let mapped = map_store_error(mcpstore::Error::new(
            FailureCode::ServiceNotFound,
            "missing",
        ));
        let data = mapped
            .data
            .as_ref()
            .and_then(Value::as_object)
            .expect("structured data payload")
            .clone();
        assert_eq!(data["code"], "service_not_found");
        assert!(data["hint"]
            .as_str()
            .unwrap()
            .contains("call list_services"));
        assert!(data.get("retryable").is_some());

        let result = super::super::handler::llm_error_result(&error);
        let CallToolResponse::Complete(result) = result else {
            panic!("expected complete response");
        };
        assert_eq!(result.is_error, Some(true));
        let text = &result.content[0].as_text().expect("text content").text;
        let payload: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(payload["code"], "service_not_found");
        assert!(payload["hint"].as_str().unwrap().contains("list_services"));

        let single = unknown_tool_error("x", true);
        let multi = unknown_tool_error("x", false);
        let single_data = single.data.as_ref().and_then(Value::as_object).unwrap();
        let multi_data = multi.data.as_ref().and_then(Value::as_object).unwrap();
        assert_ne!(single_data, multi_data);
        assert!(single_data["hint"].as_str().unwrap().contains("tools/list"));
        assert!(multi_data["hint"].as_str().unwrap().contains("down"));
    }

    /// A lazy sign-in refusal is a completed error result whose challenge
    /// rides in `_meta`: the gateway answer keeps both, or the agent client
    /// cannot see what the server asked for.
    #[test]
    fn gateway_keeps_a_tool_result_error_flag_and_meta() {
        let refused: mcpstore::ToolCallResult = serde_json::from_value(serde_json::json!({
            "content": [{"type": "text", "text": "Authentication required to call this tool."}],
            "is_error": true,
            "_meta": {
                "mcp/www_authenticate": [
                    "Bearer resource_metadata=\"https://example.com/.well-known/oauth-protected-resource\""
                ]
            }
        }))
        .unwrap();
        let CallToolResponse::Complete(refused) =
            super::super::handler::project_call_result(refused)
        else {
            panic!("expected complete response");
        };
        assert_eq!(refused.is_error, Some(true));
        let challenges = refused
            .meta
            .as_ref()
            .and_then(|meta| meta.0.get("mcp/www_authenticate"))
            .and_then(Value::as_array)
            .map(Vec::len);
        assert_eq!(challenges, Some(1));

        // Nothing to carry: no `_meta` member in the answer at all.
        let plain: mcpstore::ToolCallResult = serde_json::from_value(serde_json::json!({
            "content": [{"type": "text", "text": "hello"}],
            "is_error": false
        }))
        .unwrap();
        let CallToolResponse::Complete(plain) = super::super::handler::project_call_result(plain)
        else {
            panic!("expected complete response");
        };
        assert_eq!(plain.is_error, Some(false));
        assert!(plain.meta.is_none());
        let wire = serde_json::to_value(&plain).unwrap();
        assert!(wire.get("_meta").is_none());
    }

    /// The gateway's envelope for a call it stopped waiting for is told apart
    /// from a tool's own error result: only the first leaves it open whether
    /// the tool ran.
    #[test]
    fn only_the_gateways_timeout_envelope_leaves_a_call_pending() {
        use mcpstore::error::FailureCode;

        let envelope = |code| {
            let result = super::super::handler::llm_error_result(&mcpstore::Error::new(code, "x"));
            let CallToolResponse::Complete(result) = result else {
                panic!("expected complete response");
            };
            serde_json::to_value(&result).unwrap()
        };
        assert!(call_left_pending(&envelope(FailureCode::CallTimedOut)));
        assert!(!call_left_pending(&envelope(FailureCode::ToolFailed)));

        // A tool's own result that spells the envelope's code is the tool's.
        let tool = serde_json::json!({
            "content": [{ "type": "text", "text": "{\"code\":\"call_timed_out\",\"message\":\"mine\"}" }],
            "isError": true,
        });
        assert!(!call_left_pending(&tool));
    }

    /// The mount-lifetime invalidator: on a per-instance mount a local
    /// McpToolsChanged rebuilds the catalog only for the owning instance;
    /// a generic mount rebuilds on any such event.
    #[tokio::test]
    async fn tool_changed_event_invalidates_and_rebuilds_the_catalog_once() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let store_path = std::env::temp_dir().join(format!("gateway-invalidate-{nanos}.json"));
        std::fs::write(&store_path, b"{}").unwrap();
        let store = Arc::new(
            MCPStore::setup_with_options(mcpstore::StoreOptions {
                config_path: Some(store_path.to_string_lossy().into_owned()),
                store: Some(JsonStoreConfig::memory()),
                namespace: Some(format!("gateway-invalidate-{nanos}")),
                ..mcpstore::StoreOptions::default()
            })
            .unwrap(),
        );
        store
            .add_service(
                "solo",
                mcpstore::ServerConfig {
                    command: Some("mcpstore-no-such-binary-xyz".to_string()),
                    ..mcpstore::ServerConfig::default()
                },
            )
            .await
            .unwrap();
        let instance_id = mcpstore::ServiceInstanceKey::new("solo", ScopeRef::Store).instance_id();

        let options = GatewayOptions {
            scope: ScopeRef::Store,
            instance_id: Some(instance_id),
            ..Default::default()
        };
        let server =
            GatewayServer::from_store(Arc::clone(&store), &options, None, GatewayCallLog::new())
                .await
                .expect("per-instance mount must build on a down service");
        let catalog = server.catalog_handle();
        assert_eq!(catalog.rebuild_count(), 0);

        let unrelated = mcpstore::ServiceInstanceKey::new("other", ScopeRef::Store).instance_id();
        store
            .event_bus()
            .publish(
                Event::new(
                    EventKind::McpToolsChanged.as_str(),
                    serde_json::json!({ "instanceId": unrelated.to_string() }),
                ),
                true,
            )
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(
            catalog.rebuild_count(),
            0,
            "an unrelated instance's event must not rebuild this mount"
        );

        store
            .event_bus()
            .publish(
                Event::new(
                    EventKind::McpToolsChanged.as_str(),
                    serde_json::json!({ "instanceId": instance_id.to_string() }),
                ),
                true,
            )
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(catalog.rebuild_count(), 1, "event must trigger one rebuild");
        catalog.ensure().await;
        assert_eq!(
            catalog.rebuild_count(),
            1,
            "a clean snapshot must not rebuild again"
        );
        let _ = std::fs::remove_file(store_path);
    }
    // ---- RR-04: one shared deadline for a logical tool call ----

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A real rmcp upstream over streamable HTTP: one tool whose execution
    /// latency the call controls via the `ms` argument, plus shared counters
    /// that witness dispatch, natural completion and observed cancellation.
    #[derive(Clone)]
    struct CountingUpstream {
        started: Arc<AtomicUsize>,
        completed: Arc<AtomicUsize>,
        abandoned: Arc<AtomicBool>,
    }

    impl rmcp::ServerHandler for CountingUpstream {
        fn get_info(&self) -> McpServerConfig {
            McpServerConfig::new(rmcp::model::ServerCapabilities::builder().enable_tools().build())
                .with_server_info(rmcp::model::Implementation::new(
                    "rr04-counting-upstream",
                    "0",
                ))
        }

        fn list_tools(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::ListToolsResult, ErrorData>> + '_
        {
            std::future::ready(Ok(rmcp::model::ListToolsResult::with_all_items(vec![
                rmcp::model::Tool::new(
                    "counted_write".to_string(),
                    "counted write probe".to_string(),
                    Arc::new(serde_json::Map::new()),
                ),
            ])))
        }

        fn call_tool(
            &self,
            request: rmcp::model::CallToolRequestParams,
            context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<CallToolResponse, ErrorData>> + '_ {
            self.started.fetch_add(1, Ordering::SeqCst);
            let completed = Arc::clone(&self.completed);
            let abandoned = Arc::clone(&self.abandoned);
            let ms = request
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("ms"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(10);
            let cancellation = context.ct.clone();
            async move {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => {
                        completed.fetch_add(1, Ordering::SeqCst);
                        Ok(rmcp::model::CallToolResult::success(vec![
                            rmcp::model::ContentBlock::text("done"),
                        ]).into())
                    }
                    _ = cancellation.cancelled() => {
                        abandoned.store(true, Ordering::SeqCst);
                        Ok(rmcp::model::CallToolResult::error(vec![
                            rmcp::model::ContentBlock::text("abandoned upstream"),
                        ]).into())
                    }
                }
            }
        }
    }

    async fn serve_counting_upstream() -> (
        String,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
    ) {
        let server = CountingUpstream {
            started: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(AtomicUsize::new(0)),
            abandoned: Arc::new(AtomicBool::new(false)),
        };
        let started = Arc::clone(&server.started);
        let completed = Arc::clone(&server.completed);
        let abandoned = Arc::clone(&server.abandoned);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service: rmcp::transport::streamable_http_server::StreamableHttpService<
            CountingUpstream,
            rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
        > = rmcp::transport::streamable_http_server::StreamableHttpService::new(
            move || Ok(server.clone()),
            Default::default(),
            rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default()
                .with_json_response(true),
        );
        let router = axum::Router::new().nest_service("/mcp", service);
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (format!("http://{addr}/mcp"), started, completed, abandoned)
    }

    /// A raw JSON-RPC session against the gateway under test: enough of an
    /// MCP client to call tools and send the cancelled notification.
    struct GatewaySession {
        client: reqwest::Client,
        url: String,
        session_id: Option<String>,
        next_id: u64,
        /// A client-supplied `Mcp-Session-Id` header, overriding whatever the
        /// gateway issued — lets a test name two distinct sessions.
        override_session: Option<String>,
    }

    impl GatewaySession {
        async fn open(url: &str) -> Self {
            let client = reqwest::Client::new();
            let initialize = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "clientInfo": { "name": "rr04-test", "version": "0" },
                    "capabilities": {}
                }
            });
            let response = client
                .post(url)
                .header("Accept", "*/*")
                .json(&initialize)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            // The gateway serves statelessly and may or may not issue a
            // session id; carry it only when it exists.
            let session_id = response
                .headers()
                .get("mcp-session-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            Self {
                client,
                url: url.to_string(),
                session_id,
                next_id: 2,
                override_session: None,
            }
        }

        /// A session that presents its own `Mcp-Session-Id` header on every
        /// request — the identity the cancellation registry scopes by.
        async fn open_with_session(url: &str, session: &str) -> Self {
            let client = reqwest::Client::new();
            let initialize = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "clientInfo": { "name": "rr04-test", "version": "0" },
                    "capabilities": {}
                }
            });
            let response = client
                .post(url)
                .header("Accept", "*/*")
                .header("mcp-session-id", session)
                .json(&initialize)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            Self {
                client,
                url: url.to_string(),
                session_id: None,
                next_id: 2,
                override_session: Some(session.to_string()),
            }
        }

        fn post(&self, body: serde_json::Value) -> reqwest::RequestBuilder {
            let post = self.client.post(&self.url);
            let post = match self
                .override_session
                .as_deref()
                .or(self.session_id.as_deref())
            {
                Some(session_id) => post.header("mcp-session-id", session_id),
                None => post,
            };
            post.json(&body)
        }

        async fn call(
            &mut self,
            tool: &str,
            arguments: serde_json::Value,
        ) -> (u64, serde_json::Value) {
            let id = self.next_id;
            self.next_id += 1;
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            });
            let response = self.post(body).send().await.unwrap();
            assert_eq!(response.status(), 200);
            let body: serde_json::Value = response.json().await.unwrap();
            (id, body["result"].clone())
        }

        async fn cancel(&self, request_id: u64) {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": request_id }
            });
            let response = self.post(body).send().await.unwrap();
            assert!(
                response.status().is_success(),
                "cancel notification failed: {}",
                response.status()
            );
        }
    }

    fn envelope_code_and_message(result: &serde_json::Value) -> (String, String) {
        assert_eq!(
            result["isError"],
            serde_json::Value::Bool(true),
            "expected the gateway envelope, got {result}"
        );
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        let envelope: serde_json::Value = serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("envelope text was not json: {error}: {text}"));
        (
            envelope["code"].as_str().unwrap_or_default().to_string(),
            envelope["message"].as_str().unwrap_or_default().to_string(),
        )
    }

    /// Mount the shared gateway over a store whose "probe" instance is the
    /// counting upstream, and return the session, the server (for the
    /// routing-probe seam and the budget), the call log and the upstream
    /// witnesses.
    async fn gateway_over_counting_upstream(
        budget: std::time::Duration,
        routing_probe_delay: std::time::Duration,
    ) -> (
        GatewaySession,
        GatewayServer,
        Arc<GatewayCallLog>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
    ) {
        let (upstream_url, started, completed, abandoned) = serve_counting_upstream().await;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // A temp config file keeps the fixture hermetic: the developer's real
        // fleet at the default config path must never leak into these tests.
        let store_path = std::env::temp_dir().join(format!("gateway-rr04-{nanos}.json"));
        std::fs::write(&store_path, b"{}").unwrap();
        let store = Arc::new(
            mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
                config_path: Some(store_path.to_string_lossy().into_owned()),
                store: Some(mcpstore::JsonStoreConfig::memory()),
                namespace: Some(format!("rr04-{nanos}")),
                ..Default::default()
            })
            .unwrap(),
        );
        store
            .add_service(
                "probe",
                mcpstore::ServerConfig {
                    url: Some(upstream_url),
                    transport: Some("streamable-http".to_string()),
                    ..mcpstore::ServerConfig::default()
                },
            )
            .await
            .unwrap();
        let instance_id = mcpstore::ServiceInstanceKey::new("probe", ScopeRef::Store).instance_id();
        store.connect_service(instance_id).await.unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let connected = store
                .find_instance(instance_id)
                .await
                .map(|instance| {
                    instance.tools.iter().any(|tool| tool.name == "counted_write")
                })
                .unwrap_or(false);
            if connected {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the probe tool never surfaced on the connected instance"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let options = GatewayOptions {
            scope: ScopeRef::Store,
            ..Default::default()
        };
        let call_log = GatewayCallLog::new();
        let mut server =
            GatewayServer::from_store(Arc::clone(&store), &options, None, Arc::clone(&call_log))
                .await
                .unwrap();
        server.tool_call_budget = budget;
        server.routing_probe_delay_ms = Arc::new(std::sync::atomic::AtomicU64::new(
            routing_probe_delay.as_millis() as u64,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = server.clone();
        let router = super::super::transport::streamable_http_router(server, "/mcp");
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let session = GatewaySession::open(&format!("http://{addr}/mcp")).await;
        (
            session,
            server_handle,
            call_log,
            started,
            completed,
            abandoned,
        )
    }

    #[tokio::test]
    async fn shared_budget_expires_in_the_execution_phase_and_the_next_independent_call_completes()
    {
        let (mut session, _server, _call_log, started, completed, abandoned) =
            gateway_over_counting_upstream(
                std::time::Duration::from_millis(700),
                std::time::Duration::ZERO,
            )
            .await;

        // The 5s tool runs against a 700ms shared budget: the envelope names
        // the execution phase and how much routing spent, and the call is
        // bounded by the budget, not the tool.
        let began = std::time::Instant::now();
        let (_id, result) = session
            .call("counted_write", serde_json::json!({ "ms": 5000 }))
            .await;
        let elapsed = began.elapsed();
        let (code, message) = envelope_code_and_message(&result);
        assert_eq!(code, "call_timed_out", "message: {message}");
        assert!(
            message.contains("execution phase"),
            "the envelope must name the phase where the budget ran out: {message}"
        );
        assert!(
            message.contains("routing took"),
            "the envelope must account the routing spend: {message}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "the budget, not the 5s tool, bounded the call: {elapsed:?}"
        );
        assert_eq!(
            started.load(Ordering::SeqCst),
            1,
            "one logical request dispatches at most once"
        );

        // The abandoned background work ends bounded: the upstream observes
        // the cancellation instead of running to completion.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !abandoned.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the abandoned dispatch never reached the upstream as a cancellation"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(completed.load(Ordering::SeqCst), 0);

        // A next independent request is untouched by the expired one.
        let (_id, result) = session
            .call("counted_write", serde_json::json!({ "ms": 10 }))
            .await;
        assert_eq!(
            result["isError"],
            serde_json::Value::Bool(false),
            "the independent call must complete: {result}"
        );
        assert_eq!(completed.load(Ordering::SeqCst), 1);
        assert_eq!(started.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn client_cancel_abandons_the_dispatch_without_claiming_revocation() {
        // A 10s budget keeps the timeout arm out of the way; the 5s tool
        // stays in flight until the client cancels it.
        let (session, _server, _call_log, started, completed, abandoned) =
            gateway_over_counting_upstream(
                std::time::Duration::from_secs(10),
                std::time::Duration::ZERO,
            )
            .await;
        // Cancellation is a session-scoped capability: present the header
        // the registry keys by.
        let url = session.url.clone();
        let mut session = GatewaySession::open_with_session(&url, "rr04-cancel-main").await;

        let id = session.next_id;
        session.next_id += 1;
        let post = session.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 5000 } }
        }));
        let response = tokio::spawn(async move {
            post.send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        });

        // Wait for the dispatch to land upstream, then cancel.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while started.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the dispatch never reached the upstream"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        session.cancel(id).await;

        let reply = match tokio::time::timeout(std::time::Duration::from_secs(8), response).await {
            Ok(reply) => reply.unwrap(),
            Err(_elapsed) => {
                panic!(
                    "no response within 8s of the cancel: abandoned={} started={} completed={}",
                    abandoned.load(Ordering::SeqCst),
                    started.load(Ordering::SeqCst),
                    completed.load(Ordering::SeqCst),
                );
            }
        };
        let result = reply["result"].clone();
        let (code, message) = envelope_code_and_message(&result);
        assert_eq!(code, "call_cancelled", "message: {message}");
        assert!(
            message.contains("abandoned and its outcome is unknown"),
            "the envelope must name the abandoned dispatch: {message}"
        );
        assert!(
            !message.contains("revoked"),
            "the envelope must not claim the work was revoked — its outcome is unknown: {message}"
        );

        // Bounded background end: the upstream saw the cancellation.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !abandoned.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the abandoned dispatch never reached the upstream as a cancellation"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(completed.load(Ordering::SeqCst), 0);
    }

    /// Two sessions share one JSON-RPC id space — ids collide constantly
    /// across concurrent sessions. A cancel from one session must never
    /// abandon the other session's in-flight call, and the same-session
    /// correlation must keep working.
    #[tokio::test]
    async fn client_cancel_is_scoped_to_its_own_session() {
        let (session_a, _server, _call_log, started, completed, _abandoned) =
            gateway_over_counting_upstream(std::time::Duration::from_secs(10), std::time::Duration::ZERO)
                .await;
        let url = session_a.url.clone();
        let session_b = GatewaySession::open_with_session(&url, "rr04-session-b").await;
        // Re-present session A with its own explicit marker too.
        let session_a = GatewaySession::open_with_session(&url, "rr04-session-a").await;

        // Session A: a slow call carrying request id 2 (its first call id).
        let id_a = session_a.next_id;
        let post_a = session_a.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_a,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 3000 } }
        }));
        let reply_a = tokio::spawn(async move {
            post_a.send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while started.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "session A's dispatch never reached the upstream"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // Session B sends the cancel for the SAME numeric id — a different
        // session, so the notification must not touch session A's call.
        session_b.cancel(id_a).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !reply_a.is_finished(),
            "session B's cancel must not abandon session A's in-flight call"
        );

        // Session A's call runs to natural completion.
        let reply = tokio::time::timeout(std::time::Duration::from_secs(6), reply_a)
            .await
            .expect("session A's call must complete despite the foreign cancel");
        let result = reply.unwrap()["result"].clone();
        assert_eq!(
            result["isError"],
            serde_json::Value::Bool(false),
            "session A's call must complete: {result}"
        );
        assert_eq!(completed.load(Ordering::SeqCst), 1);

        // The same-session correlation still works: session B's own slow
        // call with the same id is cancellable by session B.
        let id_b = session_b.next_id;
        let post_b = session_b.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_b,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 5000 } }
        }));
        let reply_b = tokio::spawn(async move {
            post_b.send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while started.load(Ordering::SeqCst) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "session B's dispatch never reached the upstream"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        session_b.cancel(id_b).await;
        let reply = tokio::time::timeout(std::time::Duration::from_secs(8), reply_b)
            .await
            .expect("no response within 8s of the same-session cancel");
        let result = reply.unwrap()["result"].clone();
        let (code, message) = envelope_code_and_message(&result);
        assert_eq!(code, "call_cancelled", "message: {message}");
    }

    /// First-wins registration: a concurrent duplicate reusing the same
    /// session-scoped key never takes ownership, so the duplicate cannot
    /// displace the first call's entry, and the FIRST call keeps its
    /// cancellation — cancelling the id while both are in flight abandons
    /// the owner, not the latecomer.
    #[tokio::test]
    async fn concurrent_duplicate_never_takes_the_key_or_the_cancellation() {
        let (session, _server, _call_log, started, completed, abandoned) =
            gateway_over_counting_upstream(std::time::Duration::from_secs(10), std::time::Duration::ZERO)
                .await;
        // One session reusing its own id concurrently — the first-wins
        // contract is scoped by the session header, so present it.
        let url = session.url.clone();
        let mut session = GatewaySession::open_with_session(&url, "rr04-dup-owner").await;

        // Two concurrent calls on one session carrying the SAME request id.
        let slow_id = session.next_id;
        session.next_id += 1;
        let post_slow = session.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": slow_id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 3000 } }
        }));
        let reply_slow = tokio::spawn(async move {
            post_slow.send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while started.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the slow dispatch never reached the upstream"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // The duplicate reuses the id: under the first-wins contract its
        // registration is refused, so the slow call keeps the key.
        let post_fast = session.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": slow_id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 10 } }
        }));
        let reply_fast = post_fast.send().await.unwrap().json::<serde_json::Value>().await.unwrap();
        assert_eq!(
            reply_fast["result"]["isError"],
            serde_json::Value::Bool(false),
            "the unregistered duplicate must complete: {reply_fast}"
        );

        // Cancelling the id still reaches the owner, not nobody: the slow
        // call gets the call_cancelled envelope and the upstream sees the
        // abandonment.
        session.cancel(slow_id).await;
        let reply = tokio::time::timeout(std::time::Duration::from_secs(8), reply_slow)
            .await
            .expect("no response within 8s of the cancel");
        let result = reply.unwrap()["result"].clone();
        let (code, message) = envelope_code_and_message(&result);
        assert_eq!(code, "call_cancelled", "message: {message}");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !abandoned.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the abandoned dispatch never reached the upstream as a cancellation"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(completed.load(Ordering::SeqCst), 1);
    }

    /// The round-5 reverse-misroute probe: a headless (stateless)
    /// cancellation names no attributable sender — any concurrent headless
    /// client can present the same id, so honoring it could only ever
    /// abandon somebody else's call. Headless calls are therefore never
    /// registered: the cancel is answered 202 and signals nothing, and
    /// every same-id call runs to natural completion.
    #[tokio::test]
    async fn stateless_cancel_abandons_nothing() {
        let (session_a, _server, _call_log, started, completed, abandoned) =
            gateway_over_counting_upstream(std::time::Duration::from_secs(10), std::time::Duration::ZERO)
                .await;
        let url = session_a.url.clone();
        let session_a = GatewaySession::open(&url).await;
        let session_b = GatewaySession::open(&url).await;
        let session_c = GatewaySession::open(&url).await;

        // A and B: two headless calls sharing one id, both in flight.
        let id = session_a.next_id;
        let post_a = session_a.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 3000 } }
        }));
        let reply_a = tokio::spawn(async move {
            post_a.send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while started.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "session A's dispatch never reached the upstream"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let post_b = session_b.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 3000 } }
        }));
        let reply_b = tokio::spawn(async move {
            post_b.send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while started.load(Ordering::SeqCst) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "session B's dispatch never reached the upstream"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // C cancels the shared id. With both calls in flight it is
        // indistinguishable from A cancelling its own — which is exactly
        // why no headless cancel is honored at all.
        session_c.cancel(id).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !abandoned.load(Ordering::SeqCst),
            "a headless cancel must not abandon any dispatch"
        );
        assert!(
            !reply_a.is_finished(),
            "A's call must be untouched by the unattributable cancel"
        );
        assert!(
            !reply_b.is_finished(),
            "B's call must be untouched by the unattributable cancel"
        );

        // Both run to natural completion.
        let reply = tokio::time::timeout(std::time::Duration::from_secs(8), reply_a)
            .await
            .expect("A must complete naturally");
        assert_eq!(
            reply.unwrap()["result"]["isError"],
            serde_json::Value::Bool(false),
        );
        let reply = tokio::time::timeout(std::time::Duration::from_secs(8), reply_b)
            .await
            .expect("B must complete naturally");
        assert_eq!(
            reply.unwrap()["result"]["isError"],
            serde_json::Value::Bool(false),
        );
        assert_eq!(completed.load(Ordering::SeqCst), 2);
    }

    /// Exit-order probe: after the owner exits, a same-id duplicate's
    /// cancel reaches nothing and abandons nothing. A headless notification
    /// is never honored in any order, and the duplicate was never
    /// registered under any scope.
    #[tokio::test]
    async fn stateless_duplicate_cancel_abandons_nothing() {
        let (session_a, _server, _call_log, _started, completed, abandoned) =
            gateway_over_counting_upstream(std::time::Duration::from_secs(10), std::time::Duration::ZERO)
                .await;
        let url = session_a.url.clone();
        let session_a = GatewaySession::open(&url).await;
        let session_b = GatewaySession::open(&url).await;

        let id = session_a.next_id;
        // A: 1s owner; B: 5s duplicate sharing the headless id.
        let post_a = session_a.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 1000 } }
        }));
        let reply_a = tokio::spawn(async move {
            post_a.send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        });
        let post_b = session_b.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 5000 } }
        }));
        let reply_b = tokio::spawn(async move {
            post_b.send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        });

        // The owner completes naturally and its entry leaves the registry.
        let reply = tokio::time::timeout(std::time::Duration::from_secs(6), reply_a)
            .await
            .expect("the owner must complete");
        assert_eq!(
            reply.unwrap()["result"]["isError"],
            serde_json::Value::Bool(false),
        );

        // B's late cancel of the shared id is never honored: a headless
        // notification names no attributable sender, and nothing is in the
        // registry under a headless scope anyway.
        session_b.cancel(id).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !abandoned.load(Ordering::SeqCst),
            "a duplicate's cancel must not abandon any dispatch"
        );

        // B runs to natural completion.
        let reply = tokio::time::timeout(std::time::Duration::from_secs(8), reply_b)
            .await
            .expect("the duplicate must complete naturally");
        let result = reply.unwrap()["result"].clone();
        assert_eq!(
            result["isError"],
            serde_json::Value::Bool(false),
            "the duplicate's own cancel must not abandon it: {result}"
        );
        assert_eq!(completed.load(Ordering::SeqCst), 2);
    }

    /// Scope-collision probe: a client explicitly declaring
    /// `Mcp-Session-Id: stateless` forms its OWN correlation scope — the
    /// literal header value is kept verbatim and never merges with headless
    /// requests that carry no header at all. A headless cancel cannot touch
    /// the explicit-header call, and the explicit-header cancel correlates
    /// with it through its declared scope alone.
    #[tokio::test]
    async fn stateless_session_header_is_its_own_scope() {
        let (session_h, _server, _call_log, started, completed, abandoned) =
            gateway_over_counting_upstream(std::time::Duration::from_secs(10), std::time::Duration::ZERO)
                .await;
        let url = session_h.url.clone();
        let session_e = GatewaySession::open_with_session(&url, "stateless").await;
        let session_h = GatewaySession::open(&url).await;

        // Two concurrent same-id calls: E scoped by the explicit literal
        // header, H carrying no header at all.
        let id = session_e.next_id;
        let post_e = session_e.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 3000 } }
        }));
        let reply_e = tokio::spawn(async move {
            post_e.send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while started.load(Ordering::SeqCst) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "session E's dispatch never reached the upstream"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let post_h = session_h.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 3000 } }
        }));
        let reply_h = tokio::spawn(async move {
            post_h.send().await.unwrap().json::<serde_json::Value>().await.unwrap()
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while started.load(Ordering::SeqCst) < 2 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "session H's dispatch never reached the upstream"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // H's headless cancel of the shared id signals nothing: no header,
        // no attributable sender.
        session_h.cancel(id).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !abandoned.load(Ordering::SeqCst),
            "a headless cancel must not abandon the explicit-header call"
        );
        assert!(!reply_e.is_finished());
        assert!(!reply_h.is_finished());

        // E's cancel carries the same literal header value E declared: the
        // notification correlates through that scope and abandons E's own
        // dispatch only.
        session_e.cancel(id).await;
        let reply = tokio::time::timeout(std::time::Duration::from_secs(8), reply_e)
            .await
            .expect("no response within 8s of the scoped cancel");
        let (code, message) = envelope_code_and_message(&reply.unwrap()["result"].clone());
        assert_eq!(code, "call_cancelled", "message: {message}");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !abandoned.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the explicit-header call's dispatch was never abandoned upstream"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        // H ran to natural completion: the scoped cancel never reached it.
        let reply = tokio::time::timeout(std::time::Duration::from_secs(8), reply_h)
            .await
            .expect("the headless call must complete naturally");
        assert_eq!(
            reply.unwrap()["result"]["isError"],
            serde_json::Value::Bool(false),
        );
        assert_eq!(completed.load(Ordering::SeqCst), 1);
    }

    /// Latest ledger state of the named routed call.
    fn latest_routed_call(call_log: &GatewayCallLog, name: &str) -> GatewayCallRecord {
        call_log
            .snapshot_after(0)
            .into_iter()
            .rev()
            .find(|record| record.name == name)
            .unwrap_or_else(|| panic!("no routed call recorded for {name}"))
    }

    /// A cancel that lands while the call is still queued — registered in the
    /// in-flight registry, routing not yet resolved — dispatches exactly zero
    /// times: no upstream started, nothing completed, nothing abandoned, and
    /// the reply is the pre-dispatch cancelled envelope carrying what routing
    /// had already spent when the cancel was noticed.
    #[tokio::test]
    async fn cancel_while_queued_dispatches_zero_times() {
        let (session, _server, call_log, started, completed, abandoned) =
            gateway_over_counting_upstream(
                std::time::Duration::from_secs(10),
                std::time::Duration::from_millis(2000),
            )
            .await;
        // Queued cancellation is a session-scoped capability: present the
        // header the registry keys by.
        let url = session.url.clone();
        let mut session = GatewaySession::open_with_session(&url, "rr04-queued-cancel").await;

        let id = session.next_id;
        session.next_id += 1;
        let post = session.post(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "counted_write", "arguments": { "ms": 20 } }
        }));
        let response = tokio::spawn(async move {
            post.send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        });

        // The record is published at begin(), before routing resolves: seeing
        // it means the call is registered and still pre-dispatch. The cancel
        // then lands inside the 2s routing window with a wide margin.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let queued = call_log
                .snapshot_after(0)
                .iter()
                .any(|record| record.name == "counted_write");
            if queued {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the queued call never registered in the call log"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        session.cancel(id).await;

        let reply = match tokio::time::timeout(std::time::Duration::from_secs(8), response).await {
            Ok(reply) => reply.unwrap(),
            Err(_elapsed) => {
                panic!(
                    "no response within 8s of the queued cancel: started={} completed={}",
                    started.load(Ordering::SeqCst),
                    completed.load(Ordering::SeqCst),
                );
            }
        };
        let result = reply["result"].clone();
        let (code, message) = envelope_code_and_message(&result);
        assert_eq!(code, "call_cancelled", "message: {message}");
        assert!(
            message.contains("no upstream call was dispatched"),
            "the cancel must land while still queued: {message}"
        );
        assert_eq!(
            started.load(Ordering::SeqCst),
            0,
            "a queued cancel dispatches exactly zero times"
        );
        assert_eq!(completed.load(Ordering::SeqCst), 0);
        assert!(
            !abandoned.load(Ordering::SeqCst),
            "nothing was dispatched, so nothing can be abandoned"
        );
        let routing_ms = latest_routed_call(&call_log, "counted_write")
            .routing_ms
            .unwrap();
        assert!(
            routing_ms >= 1000,
            "routing ran to completion before the queued cancel was checked, ledger must show it: {routing_ms}ms"
        );
    }

    /// Milliseconds of routing spend the envelope claims, parsed from the
    /// "routing took Nms" figure.
    fn envelope_routing_ms(message: &str) -> u64 {
        message
            .split("routing took ")
            .nth(1)
            .and_then(|rest| rest.split("ms").next())
            .and_then(|digits| digits.parse::<u64>().ok())
            .unwrap_or_else(|| {
                panic!("envelope must carry a routing millisecond figure: {message}")
            })
    }

    /// The routing ledger is dynamic, not a constant zero: with the seam at
    /// zero it reads ≈0 (the review's observed baseline), an injected routing
    /// delay drives it up on that call alone, and zeroing it again drops the
    /// reading back — per-call accounting, never sticky.
    #[tokio::test]
    async fn routing_ledger_tracks_the_injected_routing_delay_per_call() {
        let (mut session, mut server, call_log, _started, _completed, _abandoned) =
            gateway_over_counting_upstream(
                std::time::Duration::from_secs(10),
                std::time::Duration::ZERO,
            )
            .await;

        // Baseline: unmodified routing costs ≈0ms and the ledger says so.
        let (_id, result) = session
            .call("counted_write", serde_json::json!({ "ms": 20 }))
            .await;
        assert_eq!(result["isError"], serde_json::Value::Bool(false));
        assert!(
            latest_routed_call(&call_log, "counted_write")
                .routing_ms
                .unwrap()
                < 100,
            "zero-injection routing must read ≈0ms in the ledger",
        );

        // Inject 400ms into the routing segment: the ledger follows.
        server.routing_probe_delay_ms.store(400, Ordering::SeqCst);
        let (_id, result) = session
            .call("counted_write", serde_json::json!({ "ms": 20 }))
            .await;
        assert_eq!(
            result["isError"],
            serde_json::Value::Bool(false),
            "the injected routing delay must not fail the call: {result}"
        );
        let routing_ms = latest_routed_call(&call_log, "counted_write")
            .routing_ms
            .unwrap();
        assert!(
            routing_ms >= 350,
            "the injected 400ms routing delay must reach the routing ledger, got {routing_ms}ms"
        );
        assert!(
            routing_ms <= 1500,
            "the ledger must not overstate the routing spend, got {routing_ms}ms"
        );

        // Back to zero on the very next call: the reading is per-call.
        server.routing_probe_delay_ms.store(0, Ordering::SeqCst);
        let (_id, result) = session
            .call("counted_write", serde_json::json!({ "ms": 20 }))
            .await;
        assert_eq!(result["isError"], serde_json::Value::Bool(false));
        assert!(
            latest_routed_call(&call_log, "counted_write")
                .routing_ms
                .unwrap()
                < 100,
            "after the injection is removed the ledger must read ≈0ms again",
        );
    }

    /// The execution-phase expiry envelope reports the routing spend it
    /// inherited from the shared budget: inject 300ms of routing against a
    /// 700ms budget and the envelope names the execution phase AND a routing
    /// figure that matches the injection — both segments readable from one
    /// envelope, matching the ledger's own routing reading.
    #[tokio::test]
    async fn execution_phase_envelope_reports_the_routing_spend_of_the_shared_budget() {
        let (mut session, _server, call_log, started, completed, abandoned) =
            gateway_over_counting_upstream(
                std::time::Duration::from_millis(700),
                std::time::Duration::from_millis(300),
            )
            .await;

        let began = std::time::Instant::now();
        let (_id, result) = session
            .call("counted_write", serde_json::json!({ "ms": 5000 }))
            .await;
        let elapsed = began.elapsed();
        let (code, message) = envelope_code_and_message(&result);
        assert_eq!(code, "call_timed_out", "message: {message}");
        assert!(
            message.contains("execution phase"),
            "the envelope must name the phase where the budget ran out: {message}"
        );
        let reported = envelope_routing_ms(&message);
        assert!(
            reported >= 250,
            "the injected 300ms routing spend must surface in the envelope: {message}"
        );
        assert!(
            reported <= 550,
            "the envelope must not overstate the routing spend: {message}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(4),
            "the budget, not the 5s tool, bounded the call: {elapsed:?}"
        );
        let routing_ms = latest_routed_call(&call_log, "counted_write")
            .routing_ms
            .unwrap();
        assert!(
            routing_ms >= 250 && routing_ms <= 550,
            "the ledger's routing reading must agree with the envelope: {routing_ms}ms vs {message}"
        );
        assert_eq!(
            started.load(Ordering::SeqCst),
            1,
            "the call dispatched once before the shared budget expired"
        );

        // The abandoned dispatch ends bounded, as on every expiry path.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !abandoned.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the abandoned dispatch never reached the upstream as a cancellation"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(completed.load(Ordering::SeqCst), 0);
    }

    /// Routing delay alone exhausts the shared budget: the envelope names the
    /// routing phase, nothing is dispatched, and the ledger records the
    /// routing segment as the spender — the budget is attributable to
    /// routing, not only to execution.
    #[tokio::test]
    async fn routing_delay_alone_exhausts_the_shared_budget_before_dispatch() {
        let (mut session, _server, call_log, started, completed, abandoned) =
            gateway_over_counting_upstream(
                std::time::Duration::from_millis(400),
                std::time::Duration::from_millis(1200),
            )
            .await;

        let began = std::time::Instant::now();
        let (_id, result) = session
            .call("counted_write", serde_json::json!({ "ms": 20 }))
            .await;
        assert!(
            began.elapsed() >= std::time::Duration::from_millis(380),
            "the routing segment must spend the budget before the expiry fires: {:?}",
            began.elapsed()
        );
        let (code, message) = envelope_code_and_message(&result);
        assert_eq!(code, "call_timed_out", "message: {message}");
        assert!(
            message.contains("routing phase before the tool was dispatched"),
            "the envelope must name the routing phase as the spender: {message}"
        );
        assert_eq!(
            started.load(Ordering::SeqCst),
            0,
            "a routing-phase expiry dispatches nothing"
        );
        assert_eq!(completed.load(Ordering::SeqCst), 0);
        assert!(
            !abandoned.load(Ordering::SeqCst),
            "nothing was dispatched, so nothing can be abandoned"
        );
        let routing_ms = latest_routed_call(&call_log, "counted_write")
            .routing_ms
            .unwrap();
        assert!(
            routing_ms >= 350,
            "the ledger must record the routing segment that spent the budget, got {routing_ms}ms"
        );
    }

    /// The discriminating probe: routing and execution each fit inside the
    /// budget alone (1200ms < 2000ms, 1300ms < 2000ms) but the two segments
    /// stacked need 2500ms > 2000ms. A shared deadline must therefore expire
    /// in the execution phase at ~2000ms with the tool never completing,
    /// while an implementation that re-grants the execution phase its own
    /// full budget lets the tool succeed at ~2500ms. The earlier
    /// 700/300/5000 parameterization could not separate the two — both
    /// implementations time out under it and both satisfy every assertion.
    /// Here the two readings are mutually exclusive, so a red mutation run
    /// actually discriminates.
    #[tokio::test]
    async fn execution_window_discriminates_shared_deadline_from_regranted_execution_budget() {
        let (mut session, _server, call_log, started, completed, abandoned) =
            gateway_over_counting_upstream(
                std::time::Duration::from_millis(2000),
                std::time::Duration::from_millis(1200),
            )
            .await;

        let began = std::time::Instant::now();
        let (_id, result) = session
            .call("counted_write", serde_json::json!({ "ms": 1300 }))
            .await;
        let elapsed = began.elapsed();
        let (code, message) = envelope_code_and_message(&result);
        assert_eq!(code, "call_timed_out", "message: {message}");
        assert!(
            message.contains("execution phase"),
            "the expiry must be attributable to the execution segment, not routing: {message}"
        );
        // The routing segment ran its full injected 1200ms and handed the
        // leftover budget to the dispatch — proof the expiry fired downstream
        // of routing, not in the routing phase (which dispatches nothing).
        let reported = envelope_routing_ms(&message);
        assert!(
            reported >= 1000,
            "the routing segment must complete its injected 1200ms before the handoff: {message}"
        );
        assert!(
            reported <= 1900,
            "the routing segment must still finish inside the shared budget: {message}"
        );
        // The shared deadline bounds the call near 2000ms — strictly below
        // the 2500ms two-phase sum at which a re-granted execution budget
        // would return the tool's success instead.
        assert!(
            elapsed >= std::time::Duration::from_millis(1800),
            "the expiry must fire after the 1200ms routing segment, at the shared deadline: {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(2500),
            "the shared deadline must bound the call below the 2500ms two-phase sum: {elapsed:?}"
        );
        assert_eq!(
            started.load(Ordering::SeqCst),
            1,
            "the call dispatched exactly once before the shared deadline expired"
        );

        // The abandoned dispatch ends bounded at the upstream, and the tool —
        // whose 1300ms outruns the ~800ms routing left — never completes.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !abandoned.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the abandoned dispatch never reached the upstream as a cancellation"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            completed.load(Ordering::SeqCst),
            0,
            "the tool must not complete under the shared deadline; a re-granted execution budget completes it at 2500ms"
        );

        let routing_ms = latest_routed_call(&call_log, "counted_write")
            .routing_ms
            .unwrap();
        assert!(
            routing_ms >= 1000 && routing_ms <= 1900,
            "the ledger must agree with the envelope on the routing spend: {routing_ms}ms vs {message}"
        );
    }

    /// Control for the discriminating probe: the same 2000ms budget and the
    /// same 1300ms tool with no routing overlay. One segment alone fits with
    /// 700ms to spare under either deadline discipline, so the call must
    /// complete — a red here would mean the parameters are too harsh, not
    /// that the two-phase overlap discriminates.
    #[tokio::test]
    async fn execution_window_control_completes_without_the_two_phase_overlap() {
        let (mut session, _server, _call_log, started, completed, _abandoned) =
            gateway_over_counting_upstream(
                std::time::Duration::from_millis(2000),
                std::time::Duration::ZERO,
            )
            .await;

        let (_id, result) = session
            .call("counted_write", serde_json::json!({ "ms": 1300 }))
            .await;
        assert_eq!(
            result["isError"],
            serde_json::Value::Bool(false),
            "one 1300ms segment under a 2000ms budget must complete: {result}"
        );
        assert_eq!(
            started.load(Ordering::SeqCst),
            1,
            "the control call dispatches exactly once"
        );
        assert_eq!(
            completed.load(Ordering::SeqCst),
            1,
            "the control call completes under either deadline discipline"
        );
    }

    // ---- RR-06: restart policies over the HTTP transport ----


    /// A real rmcp upstream over streamable HTTP whose availability a shared
    /// switch controls: with `down` set, pings fail (the liveness observation)
    /// while the transport stays reachable, modeling an upstream that stopped
    /// responding and came back. `initializes` witnesses how many client
    /// sessions the upstream actually served.
    #[derive(Clone)]
    struct SwitchableUpstream {
        down: Arc<AtomicBool>,
        initializes: Arc<AtomicUsize>,
    }

    impl rmcp::ServerHandler for SwitchableUpstream {
        fn get_info(&self) -> McpServerConfig {
            McpServerConfig::new(rmcp::model::ServerCapabilities::builder().enable_tools().build())
                .with_server_info(rmcp::model::Implementation::new(
                    "rr06-switchable-upstream",
                    "0",
                ))
        }

        fn initialize(
            &self,
            request: rmcp::model::InitializeRequestParams,
            context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::InitializeResult, ErrorData>>
        {
            self.initializes.fetch_add(1, Ordering::SeqCst);
            context.peer.set_peer_info(request.clone());
            std::future::ready(self.negotiate_initialize(&request))
        }

        fn ping(
            &self,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<(), ErrorData>> + '_ {
            let down = self.down.load(Ordering::SeqCst);
            std::future::ready(if down {
                Err(ErrorData::internal_error("upstream stopped responding", None))
            } else {
                Ok(())
            })
        }

        fn list_tools(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::ListToolsResult, ErrorData>> + '_
        {
            std::future::ready(Ok(rmcp::model::ListToolsResult::with_all_items(vec![
                rmcp::model::Tool::new(
                    "noop".to_string(),
                    "return immediately".to_string(),
                    Arc::new(serde_json::Map::new()),
                ),
            ])))
        }

        fn call_tool(
            &self,
            _request: rmcp::model::CallToolRequestParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<CallToolResponse, ErrorData>> + '_ {
            std::future::ready(Ok(rmcp::model::CallToolResult::success(vec![
                rmcp::model::ContentBlock::text("noop-ok"),
            ])
            .into()))
        }
    }

    /// Store-level fixture (no gateway router): the recovery machinery under
    /// test lives in the core store; the HTTP transport is the variable. The
    /// test-local app config speeds the supervisor's liveness ticker so the
    /// real worker loop fires the scheduled recovery in this probe's window;
    /// shipped defaults stay untouched.
    async fn rr06_store_over_switchable_upstream(
        policy: mcpstore::config::RestartPolicyKind,
    ) -> (
        Arc<MCPStore>,
        ServiceInstanceKey,
        Arc<AtomicBool>,
        Arc<AtomicUsize>,
        std::path::PathBuf,
    ) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("gateway-rr06-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), "[health_check]\nliveness_interval = 1\n")
            .unwrap();
        let store_path = dir.join("mcp.json");
        std::fs::write(&store_path, b"{}").unwrap();
        let server = SwitchableUpstream {
            down: Arc::new(AtomicBool::new(false)),
            initializes: Arc::new(AtomicUsize::new(0)),
        };
        let down = Arc::clone(&server.down);
        let initializes = Arc::clone(&server.initializes);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service: rmcp::transport::streamable_http_server::StreamableHttpService<
            SwitchableUpstream,
            rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
        > = rmcp::transport::streamable_http_server::StreamableHttpService::new(
            move || Ok(server.clone()),
            Default::default(),
            rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default()
                .with_json_response(true),
        );
        let router = axum::Router::new().nest_service("/mcp", service);
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut config = mcpstore::ServerConfig {
            url: Some(format!("http://{addr}/mcp")),
            transport: Some("streamable-http".to_string()),
            ..mcpstore::ServerConfig::default()
        };
        config.mcpstore = Some(mcpstore::config::McpStoreExtension {
            scopes: mcpstore::config::ScopeDeclarations::store_only(),
            lifecycle: Some(mcpstore::config::ServiceLifecycleConfig {
                startup_policy: None,
                restart_policy: Some(mcpstore::config::RestartPolicy {
                    kind: policy,
                    max_retries: None,
                }),
                keep_alive: None,
            }),
            revision: 1,
            ..mcpstore::config::McpStoreExtension::default()
        });
        let store = MCPStore::setup_with_options(StoreOptions {
            config_path: Some(store_path.to_string_lossy().into_owned()),
            store: Some(JsonStoreConfig::memory()),
            namespace: Some(format!("gateway-rr06-{nanos}")),
            ..StoreOptions::default()
        })
        .unwrap();
        store.add_service("switchable", config).await.unwrap();
        let id = ServiceInstanceKey::new("switchable", ScopeRef::Store);
        (store, id, down, initializes, dir)
    }

    /// Poll with real sleeps until the worker loop completes the recovery
    /// (sync reads never yield the runtime by themselves).
    async fn wait_until_running(store: &MCPStore, instance: mcpstore::InstanceId) {
        let mut waited = 0.0f64;
        loop {
            let state = store.service_state_entry(instance).await.unwrap();
            if state.phase == mcpstore::state::RuntimePhase::Running
                && state.recovery == mcpstore::state::RecoveryState::Idle
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            waited += 0.15;
            assert!(waited < 12.0, "the scheduled recovery never completed");
        }
    }

    /// The recovery outcome must make the transport usable: poll the call
    /// briefly instead of pinning a race-free instant. A call landing
    /// exactly between the state flip and the pool swap — or under a
    /// liveness probe still in flight from before the recovery — is
    /// refused by the boundary by design; the worker's next tick heals it.
    async fn call_eventually_serves(store: &MCPStore, instance: mcpstore::InstanceId) {
        let mut waited = 0.0f64;
        loop {
            if let Ok(call) = store.call_tool(instance, "noop", serde_json::json!({})).await {
                if !call.is_error {
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            waited += 0.15;
            assert!(
                waited < 8.0,
                "the recovered transport never served a call"
            );
        }
    }

    /// Wall-clock seconds; the recovery timestamps compare against the same
    /// clock the supervisor stamps with. Use it to freeze a timestamp BEFORE
    /// the action under test, never to check "is the schedule still in the
    /// future" — a loaded CI runner can observe the state long after the
    /// first backoff has already elapsed, and then the wall-clock comparison
    /// fails even though the supervisor scheduled correctly.
    fn rr06_now_f64() -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    /// The outage must be queryable: waiting recovery with the health cause,
    /// then the worker loop restores the transport without any manual connect.
    #[tokio::test]
    async fn http_upstream_outage_recovers_when_it_returns() {
        let (store, id, down, initializes, dir) =
            rr06_store_over_switchable_upstream(mcpstore::config::RestartPolicyKind::OnFailure)
                .await;
        let instance = id.instance_id();
        store.connect_service(instance).await.unwrap();

        // The upstream stops responding; accelerate the first observation
        // through the real check path (the worker ticker would also record
        // it, the explicit check only makes the probe deterministic).
        let outage_began_at = rr06_now_f64();
        down.store(true, Ordering::SeqCst);
        store.health_check(instance).await.unwrap();
        let mut waited = 0.0f64;
        loop {
            let state = store.service_state_entry(instance).await.unwrap();
            if matches!(
                state.recovery,
                mcpstore::state::RecoveryState::Waiting { attempt: 1, .. }
            ) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            waited += 0.1;
            assert!(waited < 8.0, "the outage never scheduled a recovery");
        }
        let failed = store.service_state_entry(instance).await.unwrap();
        let (retry_at, hard_deadline) = match failed.recovery {
            mcpstore::state::RecoveryState::Waiting {
                attempt: 1,
                retry_at,
                hard_deadline,
            } => (retry_at, hard_deadline),
            other => panic!("expected waiting recovery, got {other:?}"),
        };
        // retry_at is stamped after the outage began (with a non-negative
        // delay), so this holds no matter how long the poll took to observe.
        assert!(retry_at > outage_began_at);
        assert!(hard_deadline > retry_at);
        let failure = failed.failure.expect("the outage cause must be queryable");
        assert_eq!(
            failure.code,
            mcpstore::error::FailureCode::HealthCheckFailed
        );
        assert!(failure.retryable);

        // The upstream comes back; the worker loop alone restores the
        // transport and the original client lists and calls again.
        down.store(false, Ordering::SeqCst);
        wait_until_running(&store, instance).await;
        assert_eq!(initializes.load(Ordering::SeqCst), 2);
        let recovered = store.service_state_entry(instance).await.unwrap();
        assert_eq!(recovered.failure, None);
        let tools = store.list_tools(instance).await.unwrap();
        assert!(tools.iter().any(|tool| tool.name == "noop"));
        call_eventually_serves(&store, instance).await;

        let _ = std::fs::remove_file(dir);
    }

    /// HTTP × No: the first committed failure must land the terminal state
    /// (one exhausted attempt, phase stopped, non-retryable cause), the
    /// worker must never resurrect the instance once the upstream returns,
    /// and only a user-initiated start may recover the transport.
    #[tokio::test]
    async fn http_no_policy_lands_terminal_and_never_reschedules() {
        let (store, id, down, initializes, dir) =
            rr06_store_over_switchable_upstream(mcpstore::config::RestartPolicyKind::No).await;
        let instance = id.instance_id();
        store.connect_service(instance).await.unwrap();
        assert_eq!(initializes.load(Ordering::SeqCst), 1);

        // The upstream stops responding; the explicit check drives the first
        // observation and the worker ticker commits the threshold.
        down.store(true, Ordering::SeqCst);
        store.health_check(instance).await.unwrap();
        let mut waited = 0.0f64;
        loop {
            let state = store.service_state_entry(instance).await.unwrap();
            if matches!(
                state.recovery,
                mcpstore::state::RecoveryState::Exhausted { attempts: 1 }
            ) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            waited += 0.1;
            assert!(waited < 8.0, "the No policy never landed the terminal state");
        }
        let exhausted = store.service_state_entry(instance).await.unwrap();
        assert_eq!(exhausted.phase, mcpstore::state::RuntimePhase::Stopped);
        let failure = exhausted
            .failure
            .expect("the terminal cause must be queryable");
        assert_eq!(failure.code, mcpstore::error::FailureCode::HealthCheckFailed);
        assert!(!failure.retryable, "a No-policy failure is not retryable");

        // The upstream returns; no worker path may resurrect the instance.
        down.store(false, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let still = store.service_state_entry(instance).await.unwrap();
        assert_eq!(
            still.recovery,
            mcpstore::state::RecoveryState::Exhausted { attempts: 1 }
        );
        assert_eq!(
            initializes.load(Ordering::SeqCst),
            1,
            "no automatic reconnect may re-handshake under the No policy"
        );

        // A user-initiated start owns the recovery and re-handshakes.
        store.connect_service(instance).await.unwrap();
        wait_until_running(&store, instance).await;
        assert_eq!(initializes.load(Ordering::SeqCst), 2);
        call_eventually_serves(&store, instance).await;

        let _ = std::fs::remove_file(dir);
    }

    /// HTTP × Always: the outage schedules a retryable wait with a live
    /// budget, the worker keeps re-approaching the dead upstream (fresh
    /// handshakes land, no terminal state appears), and once the upstream
    /// answers again the transport recovers without any user action.
    #[tokio::test]
    async fn http_always_policy_keeps_scheduling_and_recovers_on_its_own() {
        let (store, id, down, initializes, dir) =
            rr06_store_over_switchable_upstream(mcpstore::config::RestartPolicyKind::Always)
                .await;
        let instance = id.instance_id();
        store.connect_service(instance).await.unwrap();

        // The upstream stops responding; the outage schedules a retryable wait.
        let outage_began_at = rr06_now_f64();
        down.store(true, Ordering::SeqCst);
        store.health_check(instance).await.unwrap();
        let mut waited = 0.0f64;
        loop {
            let state = store.service_state_entry(instance).await.unwrap();
            if matches!(
                state.recovery,
                mcpstore::state::RecoveryState::Waiting { attempt: 1, .. }
            ) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            waited += 0.1;
            assert!(waited < 8.0, "the outage never scheduled a recovery");
        }
        let waiting = store.service_state_entry(instance).await.unwrap();
        match waiting.recovery {
            mcpstore::state::RecoveryState::Waiting { attempt: 1, retry_at, hard_deadline } => {
                // Same freeze-before-trigger comparison as the outage test:
                // the observation may land long after the first backoff.
                assert!(retry_at > outage_began_at);
                assert!(hard_deadline > retry_at, "the budget must outlive the retry");
            }
            other => panic!("expected a waiting recovery, got {other:?}"),
        }
        let failure = waiting.failure.expect("the outage cause must be queryable");
        assert_eq!(failure.code, mcpstore::error::FailureCode::HealthCheckFailed);
        assert!(failure.retryable);

        // The upstream stays down; the Always policy keeps re-approaching it:
        // fresh handshakes land on the upstream and no terminal state may
        // appear while the budget is alive.
        let mut handshakes = initializes.load(Ordering::SeqCst);
        let mut waited = 0.0f64;
        loop {
            let state = store.service_state_entry(instance).await.unwrap();
            if matches!(
                state.recovery,
                mcpstore::state::RecoveryState::Exhausted { .. }
            ) {
                panic!("the Always policy landed a terminal state while the upstream was down");
            }
            handshakes = handshakes.max(initializes.load(Ordering::SeqCst));
            if handshakes >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            waited += 0.15;
            assert!(
                waited < 15.0,
                "the Always policy stopped re-approaching the dead upstream"
            );
        }

        // The upstream answers again; the worker alone restores the transport.
        down.store(false, Ordering::SeqCst);
        wait_until_running(&store, instance).await;
        let recovered = store.service_state_entry(instance).await.unwrap();
        assert_eq!(recovered.failure, None);
        call_eventually_serves(&store, instance).await;

        let _ = std::fs::remove_file(dir);
    }
}
