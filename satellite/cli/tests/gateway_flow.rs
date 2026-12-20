use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rmcp::{
    model::{
        CallToolRequestParams, ContentBlock, GetPromptRequestParams, ProtocolVersion,
        ReadResourceRequestParams, ResourceContents,
    },
    service::{ClientLifecycleMode, ClientServiceExt},
    transport::{
        streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport,
    },
};

use mcpstore::{
    CreateSessionRequest, JsonStoreConfig, MCPStore, ScopeRef, ServiceInstanceKey,
    SessionToolSelection, StoreOptions,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn discover_lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("failed to resolve repo root")
}

fn fixture_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mock_mcp_server.py")
        .canonicalize()
        .expect("failed to resolve fixture server path")
}

/// The strictly-serial controllable-delay fixture backing the execution-window
/// probes (witness files, per-call sleep, TOOL_NAME).
fn slow_fixture_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/slow_serial_mcp_server.py")
        .canonicalize()
        .expect("failed to resolve slow fixture server path")
}

fn cli_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mcpstore"))
}

fn unique_temp_dir() -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before unix epoch")
        .as_nanos();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "mcpstore-mcp-flow-{}-{nanos}-{id}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("failed to create temp dir");
    dir
}

fn run_cli(args: &[String]) -> Output {
    Command::new(cli_bin())
        .args(args)
        .current_dir(repo_root())
        .output()
        .expect("failed to run mcpstore cli")
}

fn reserve_local_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("failed to bind temp port");
    listener
        .local_addr()
        .expect("failed to read temp port")
        .port()
}

fn assert_success(output: &Output, step: &str) -> String {
    if !output.status.success() {
        panic!(
            "{step} failed\nstatus={}\nstdout=\n{}\nstderr=\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8_lossy(&output.stdout).to_string()
}

// Wall-clock cap only guards against hangs (daemon never binds, fixture
// never answers). Full flows spawn daemon + Python fixture + gateway and
// run alongside ~9 sibling tests; under that load 20s tripped legitimate
// runs (~15% flake), so the cap sits well above worst-case healthy time.
const TEST_TIMEOUT_SECS: u64 = 120;

async fn run_test_with_timeout<F>(name: &str, future: F) -> TestResult
where
    F: Future<Output = TestResult>,
{
    tokio::time::timeout(Duration::from_secs(TEST_TIMEOUT_SECS), future)
        .await
        .map_err(|_| format!("{name} timed out after {TEST_TIMEOUT_SECS}s"))?
}

#[tokio::test]
async fn gateway_projects_and_routes_conflicting_capabilities() -> TestResult {
    run_test_with_timeout(
        "gateway_projects_and_routes_conflicting_capabilities",
        gateway_projects_and_routes_conflicting_capabilities_inner(),
    )
    .await
}

async fn gateway_projects_and_routes_conflicting_capabilities_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let pythonpath = format!(
        "{}:{}",
        repo_root().join("satellite/python").display(),
        repo_root().join("satellite/cli/tests/fixtures").display()
    );
    let fixture = fixture_script();

    for (service_name, label) in [("first", "FIRST"), ("second", "SECOND")] {
        let add_args = vec![
            "add".to_string(),
            service_name.to_string(),
            "--config-path".to_string(),
            config_path.display().to_string(),
            "--transport".to_string(),
            "stdio".to_string(),
            "--env".to_string(),
            format!("PYTHONPATH={pythonpath}"),
            "--env".to_string(),
            format!(
                "MCPSTORE_FIXTURE_PID_FILE={}",
                temp_dir.join(format!("{service_name}.pid")).display()
            ),
            "--env".to_string(),
            format!("MCPSTORE_FIXTURE_LABEL={label}"),
            "--env".to_string(),
            "MCPSTORE_FIXTURE_TEMPLATE=1".to_string(),
            "--env".to_string(),
            format!("MCPSTORE_PRIVATE_TOKEN={label}_ENV_SECRET"),
            "--header".to_string(),
            format!("Authorization=Bearer-{label}_HEADER_SECRET"),
            "--".to_string(),
            "python3".to_string(),
            fixture.display().to_string(),
        ];
        assert_success(&run_cli(&add_args), &format!("add {service_name}"));
    }

    let first_id = ServiceInstanceKey::new("first", ScopeRef::Store).instance_id();
    let second_id = ServiceInstanceKey::new("second", ScopeRef::Store).instance_id();
    let first_namespace = "first";
    let second_namespace = "second";
    let first_prompt_namespace = format!("first__{first_id}");
    let second_prompt_namespace = format!("second__{second_id}");

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    let daemon_pid = daemon.pid();
    daemon.connect_service("first", "scope=store").await?;
    daemon.connect_service("second", "scope=store").await?;
    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "conflict gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    let tools = client.list_all_tools().await?;
    let tool_names = tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    // Same exposed name from both services merges into one list entry; calls
    // pick a max-weight candidate, and equal weights tie randomly.
    assert_eq!(tool_names, vec!["greet".to_string()]);
    let result = client
        .call_tool(
            CallToolRequestParams::new("greet").with_arguments(
                serde_json::json!({"name": "Conflict"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await?;
    let greeting = result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.to_string());
    assert!(
        greeting.as_deref() == Some("FIRST: Hello, Conflict!")
            || greeting.as_deref() == Some("SECOND: Hello, Conflict!"),
        "merged greet must route to one of the two upstream candidates, got {greeting:?}"
    );

    let resources = client.list_all_resources().await?;
    assert_eq!(resources.len(), 2);
    for (namespace, expected) in [
        (
            &first_namespace,
            "FIRST: This is the MCPStore fixture resource.",
        ),
        (
            &second_namespace,
            "SECOND: This is the MCPStore fixture resource.",
        ),
    ] {
        let resource = resources
            .iter()
            .find(|resource| resource.uri.contains(namespace) && resource.uri.ends_with("readme"))
            .expect("projected resource must include its stable namespace");
        let result = client
            .read_resource(ReadResourceRequestParams::new(resource.uri.clone()))
            .await?;
        match &result.contents[0] {
            ResourceContents::TextResourceContents { text, .. } => assert_eq!(text, expected),
            other => panic!("unexpected resource content: {other:?}"),
        }
    }

    let projected_templates = client.list_all_resource_templates().await?;
    assert_eq!(projected_templates.len(), 2);
    assert!(projected_templates
        .iter()
        .any(|resource| resource.uri_template.contains(&first_namespace)
            && resource.uri_template.contains("%7Bname%7D")));
    assert!(projected_templates
        .iter()
        .any(|resource| resource.uri_template.contains(&second_namespace)
            && resource.uri_template.contains("%7Bname%7D")));

    let prompts = client.list_all_prompts().await?;
    let public_catalog = serde_json::to_string(&(&tools, &resources, &prompts))?;
    for secret in [
        "FIRST_ENV_SECRET",
        "SECOND_ENV_SECRET",
        "FIRST_HEADER_SECRET",
        "SECOND_HEADER_SECRET",
        "MCPSTORE_PRIVATE_TOKEN",
        "Authorization",
        "PYTHONPATH",
        fixture.to_string_lossy().as_ref(),
    ] {
        assert!(
            !public_catalog.contains(secret),
            "aggregate catalog leaked sensitive configuration marker: {secret}"
        );
    }
    let prompt_names = prompts
        .iter()
        .map(|prompt| prompt.name.clone())
        .collect::<Vec<_>>();
    let first_prompt = format!("{first_prompt_namespace}__explain");
    let second_prompt = format!("{second_prompt_namespace}__explain");
    assert_eq!(
        prompt_names,
        vec![first_prompt.clone(), second_prompt.clone()]
    );
    for (prompt_name, expected) in [
        (first_prompt, "FIRST: Explain conflict via fixture prompt."),
        (
            second_prompt,
            "SECOND: Explain conflict via fixture prompt.",
        ),
    ] {
        let prompt = client
            .get_prompt(
                GetPromptRequestParams::new(prompt_name).with_arguments(
                    serde_json::json!({"topic": "conflict"})
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await?;
        match &prompt.messages[0].content {
            ContentBlock::Text(text) => assert_eq!(text.text, expected),
            other => panic!("unexpected prompt content: {other:?}"),
        }
    }

    let resource_uris = resources
        .iter()
        .map(|resource| resource.uri.clone())
        .collect::<Vec<_>>();
    client.cancel().await?;
    let upstream_pids = ["first", "second"].map(|name| {
        std::fs::read_to_string(temp_dir.join(format!("{name}.pid"))).expect("upstream fixture pid")
    });
    let _ = gateway_child.shutdown().await;

    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = connect_http_client(&base_url).await?;
    assert_eq!(daemon.pid(), daemon_pid, "proxy restart killed the daemon");
    for (name, previous) in ["first", "second"].into_iter().zip(upstream_pids) {
        assert_eq!(
            std::fs::read_to_string(temp_dir.join(format!("{name}.pid")))?,
            previous,
            "proxy restart reconnected upstream {name}"
        );
    }

    assert_eq!(
        client
            .list_all_tools()
            .await?
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>(),
        tool_names
    );
    assert_eq!(
        client
            .list_all_resources()
            .await?
            .into_iter()
            .map(|resource| resource.uri)
            .collect::<Vec<_>>(),
        resource_uris
    );
    assert_eq!(
        client
            .list_all_prompts()
            .await?
            .into_iter()
            .map(|prompt| prompt.name)
            .collect::<Vec<_>>(),
        prompt_names
    );

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_command_exposes_only_selected_instance_over_stdio() -> TestResult {
    run_test_with_timeout(
        "gateway_command_exposes_only_selected_instance_over_stdio",
        gateway_command_exposes_only_selected_instance_over_stdio_inner(),
    )
    .await
}

async fn gateway_command_exposes_only_selected_instance_over_stdio_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let pythonpath = format!(
        "{}:{}",
        repo_root().join("satellite/python").display(),
        repo_root().join("satellite/cli/tests/fixtures").display()
    );
    let fixture = fixture_script();

    for service_name in ["selected", "hidden"] {
        let add_args = vec![
            "add".to_string(),
            service_name.to_string(),
            "--config-path".to_string(),
            config_path.display().to_string(),
            "--transport".to_string(),
            "stdio".to_string(),
            "--env".to_string(),
            format!("PYTHONPATH={pythonpath}"),
            "--".to_string(),
            "python3".to_string(),
            fixture.display().to_string(),
        ];
        assert_success(&run_cli(&add_args), &format!("add {service_name}"));
    }

    let instance_id = ServiceInstanceKey::new("selected", ScopeRef::Store).instance_id();
    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("selected", "scope=store").await?;
    let gateway_child = spawn_gateway(
        &daemon,
        &["--instance-id".to_string(), instance_id.to_string()],
    )
    .await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "instance gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    let tools = client.list_all_tools().await?;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name.as_ref(), "greet");
    let result = client
        .call_tool(
            CallToolRequestParams::new("greet").with_arguments(
                serde_json::json!({"name": "Instance"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await?;
    assert_eq!(
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.as_str()),
        Some("Hello, Instance!")
    );

    let resources = client.list_all_resources().await?;
    assert_eq!(resources.len(), 1);
    assert!(resources[0].uri.contains(&instance_id.to_string()));
    let resource = client
        .read_resource(ReadResourceRequestParams::new(resources[0].uri.clone()))
        .await?;
    match &resource.contents[0] {
        ResourceContents::TextResourceContents { text, .. } => {
            assert_eq!(text, "This is the MCPStore fixture resource.");
        }
        other => panic!("unexpected resource content: {other:?}"),
    }

    assert!(client.list_all_resource_templates().await?.is_empty());
    let prompts = client.list_all_prompts().await?;
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "explain");
    let prompt = client
        .get_prompt(
            GetPromptRequestParams::new("explain").with_arguments(
                serde_json::json!({"topic": "instance"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await?;
    match &prompt.messages[0].content {
        ContentBlock::Text(text) => {
            assert_eq!(text.text, "Explain instance via fixture prompt.");
        }
        other => panic!("unexpected prompt content: {other:?}"),
    }

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_command_exposes_session_scope_over_stdio() -> TestResult {
    let Ok(redis_url) = std::env::var("MCPSTORE_TEST_REDIS_URL") else {
        eprintln!("skipping session aggregate test: MCPSTORE_TEST_REDIS_URL is not set");
        return Ok(());
    };

    run_test_with_timeout(
        "gateway_command_exposes_session_scope_over_stdio",
        gateway_command_exposes_session_scope_over_stdio_inner(redis_url),
    )
    .await
}

async fn gateway_command_exposes_session_scope_over_stdio_inner(redis_url: String) -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let namespace = format!(
        "mcpstore-mcp-session-flow-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let pythonpath = format!(
        "{}:{}",
        repo_root().join("satellite/python").display(),
        repo_root().join("satellite/cli/tests/fixtures").display()
    );
    let fixture = fixture_script();
    let config_path_arg = config_path.display().to_string();
    let store_args = [
        "--config-path",
        config_path_arg.as_str(),
        "--store",
        "redis",
        "--store-config",
        &format!(r#"{{"url":"{}"}}"#, redis_url),
        "--namespace",
        namespace.as_str(),
    ];

    let mut add_args = vec!["add".to_string(), "demo".to_string()];
    add_args.extend(store_args.iter().map(|arg| (*arg).to_string()));
    add_args.extend([
        "--transport".to_string(),
        "stdio".to_string(),
        "--env".to_string(),
        format!("PYTHONPATH={pythonpath}"),
        "--".to_string(),
        "python3".to_string(),
        fixture.display().to_string(),
    ]);
    let add_stdout = assert_success(&run_cli(&add_args), "add session fixture");
    assert!(add_stdout.contains("[Success] Service added: demo"));

    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(config_path_arg.clone()),
        store: Some(JsonStoreConfig::redis(&redis_url)),
        namespace: Some(namespace.clone()),
        ..StoreOptions::default()
    })?;
    store.load_from_source().await?;
    let instance_id = store
        .instance_id_for_scope("demo", &ScopeRef::Store)
        .await?;
    let session = store
        .create_session(CreateSessionRequest::store("aggregate-e2e"))
        .await?;
    let session = store.session_by_key(session.session_key.clone());
    session.bind_service(instance_id).await?;
    session
        .set_tool_visibility(vec![SessionToolSelection {
            instance_id,
            tool_name: "greet".to_string(),
        }])
        .await?;

    let daemon_args: Vec<String> = store_args.iter().map(|arg| (*arg).to_string()).collect();
    let daemon = TestDaemon::start(&daemon_args).await?;
    daemon.connect_service("demo", "scope=store").await?;
    let gateway_child = spawn_gateway(
        &daemon,
        &[
            "--session-key".to_string(),
            "store:aggregate-e2e".to_string(),
        ],
    )
    .await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "session gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    let tools = client.list_all_tools().await?;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name.as_ref(), "greet");

    let args = serde_json::json!({"name": "Session"})
        .as_object()
        .cloned()
        .unwrap();
    let result = client
        .call_tool(CallToolRequestParams::new("greet").with_arguments(args))
        .await?;
    assert_eq!(
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.as_str()),
        Some("Hello, Session!")
    );

    let resources = client.list_all_resources().await?;
    assert_eq!(resources.len(), 1);
    let resource = client
        .read_resource(ReadResourceRequestParams::new(resources[0].uri.clone()))
        .await?;
    match &resource.contents[0] {
        ResourceContents::TextResourceContents { text, .. } => {
            assert_eq!(text, "This is the MCPStore fixture resource.");
        }
        other => panic!("unexpected resource content: {other:?}"),
    }

    let prompts = client.list_all_prompts().await?;
    assert_eq!(prompts.len(), 1);
    let prompt = client
        .get_prompt(
            GetPromptRequestParams::new(prompts[0].name.clone()).with_arguments(
                serde_json::json!({"topic": "session"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await?;
    match &prompt.messages[0].content {
        ContentBlock::Text(text) => {
            assert_eq!(text.text, "Explain session via fixture prompt.");
        }
        other => panic!("unexpected prompt content: {other:?}"),
    }

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

/// Shared `mcpstore add` arguments for the fixture server plus the
/// catalog-scale knobs the search tests need.
#[tokio::test]
async fn diagnostic_readings_distinguish_calls_and_stay_redacted() -> TestResult {
    run_test_with_timeout(
        "diagnostic_readings_distinguish_calls_and_stay_redacted",
        diagnostic_readings_distinguish_calls_and_stay_redacted_inner(),
    )
    .await
}

/// One slow gateway call observed end to end: in-flight (calling_upstream with
/// its instance), then terminal with the failure-code vocabulary. Returns the
/// records list.
async fn poll_until_record(
    client: &reqwest::Client,
    core_url: &str,
    label: &str,
    deadline_secs: u64,
    predicate: &dyn Fn(&serde_json::Value) -> bool,
) -> Result<serde_json::Value, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(deadline_secs);
    let mut last_seen = serde_json::Value::Null;
    while tokio::time::Instant::now() < deadline {
        let body: serde_json::Value = client
            .get(format!("{core_url}/gateway/requests"))
            .send()
            .await.map_err(|error| error.to_string())?
            .json()
            .await.map_err(|error| error.to_string())?;
        for record in body["data"]["requests"].as_array().cloned().unwrap_or_default() {
            if record["name"] == *label && predicate(&record) {
                return Ok(record);
            }
            last_seen = record;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!(
        "no record for {label} matched within {deadline_secs}s; last seen: {last_seen}"
    ))
}

/// Gateway JSON-RPC session id, or None when the mount answers session-less.
async fn gateway_probe_session(
    client: &reqwest::Client,
    base: &str,
) -> Result<Option<String>, String> {
    let response = client
        .post(format!("{base}/mcp"))
        .header("Accept", "application/json")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "rr12-probe", "version": "0"}
            }
        }))
        .send()
        .await.map_err(|error| error.to_string())?;
    let sid = response
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if let Some(sid) = &sid {
        client
            .post(format!("{base}/mcp"))
            .header("Accept", "application/json")
            .header("Mcp-Session-Id", sid)
            .json(&serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .send()
            .await.map_err(|error| error.to_string())?;
    }
    Ok(sid)
}

/// One tools/call over the gateway mount; returns the JSON-RPC answer.
async fn gateway_probe_call(
    client: &reqwest::Client,
    base: &str,
    sid: Option<&str>,
    id: u64,
    name: &str,
    arguments: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut request = client
        .post(format!("{base}/mcp"))
        .header("Accept", "application/json")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }));
    if let Some(sid) = sid {
        request = request.header("Mcp-Session-Id", sid);
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    if response.status() != 200 {
        return Err(format!("gateway call status {}", response.status()));
    }
    let mut text = response.text().await.map_err(|error| error.to_string())?;
    if text.starts_with("event:") {
        text = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .collect::<Vec<_>>()
            .join("");
    }
    serde_json::from_str(&text).map_err(|error| error.to_string())
}

async fn diagnostic_readings_distinguish_calls_and_stay_redacted_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    // The writer hold file starts absent, so the daemon boots with a live
    // writer; the probe creates it only around the backlog burst.
    let hold_file = temp_dir.join("telemetry-writer-hold");
    let hold_env = hold_file.display().to_string();
    assert_success(
        &run_cli(&fixture_add_args(&config_path, "demo", &[])),
        "add demo",
    );
    assert_success(
        &run_cli(&fixture_add_args(
            &config_path,
            "slowpoke",
            &[
                ("MCPSTORE_FIXTURE_SLOW_SECS", "50".to_string()),
                ("MCPSTORE_FIXTURE_TOOLS", "slow".to_string()),
            ],
        )),
        "add slowpoke",
    );
    let daemon = TestDaemon::start_with_env(
        &[
            "--config-path".to_string(),
            config_path.display().to_string(),
        ],
        &[("MCPSTORE_TELEMETRY_WRITER_HOLD_FILE", hold_env.as_str())],
    )
    .await?;
    let client = reqwest::Client::new();
    let core_url = daemon.core_url();

    daemon.connect_service("demo", "scope=store").await?;
    daemon.connect_service("slowpoke", "scope=store").await?;
    let gateway = spawn_gateway(&daemon, &["--scope".to_string(), "store".to_string()]).await?;
    let base = format!("http://127.0.0.1:{}", gateway.port);
    let session = gateway_probe_session(&client, &base).await?;

    // Cancellation is NOT observable at the gateway and that is the current
    // product boundary, probed here as a documented negative: the gateway
    // serves every POST statelessly (its own serve loop, empty cancel pool),
    // so a client's notifications/cancelled cannot reach the in-flight
    // handler, and a transport hangup does not drop the handler either — the
    // call only ends at the budget with call_timed_out (asserted below). The
    // cancel vocabulary itself is pinned by a unit test on the record guard
    // (gateway::tests), and the store layer records call_cancelled for
    // callers that abandon their own execution future (CLI/SDK face).

    // ---- redaction at the write path: args never stored raw, results kept ----
    let answer = gateway_probe_call(
        &client,
        &base,
        session.as_deref(),
        12,
        "greet",
        serde_json::json!({"name": "SECRET-VALUE-42"}),
    )
    .await?;
    assert_eq!(
        answer["result"]["content"][0]["text"], "Hello, SECRET-VALUE-42!",
        "healthy call still answers normally: {answer}"
    );
    let history: serde_json::Value = client
        .get(format!("{core_url}/gateway/requests/history?tool=greet&limit=5"))
        .send()
        .await?
        .json()
        .await?;
    let greet_row = history["data"]["requests"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["tool"] == "greet"))
        .ok_or("greet history row missing")?;
    let args_json = greet_row["args_json"]
        .as_str()
        .ok_or("args_json missing from history row")?;
    assert!(
        args_json.contains("[redacted]") && !args_json.contains("SECRET-VALUE-42"),
        "arguments must be stored redacted: {args_json}"
    );
    assert!(
        greet_row["result_json"]
            .as_str()
            .is_some_and(|raw| raw.contains("Hello, SECRET-VALUE-42!")),
        "results are outputs, not parameters — they stay readable"
    );
    let detail: serde_json::Value = client
        .get(format!(
            "{core_url}/gateway/requests/detail/{}",
            greet_row["id"].as_i64().ok_or("row id missing")?
        ))
        .send()
        .await?
        .json()
        .await?;
    let detail_args = detail["data"]["args_json"].as_str().unwrap_or_default();
    assert!(
        detail_args.contains("[redacted]") && !detail_args.contains("SECRET-VALUE-42"),
        "detail face redacts arguments too: {detail_args}"
    );
    // ---- backlog and drain: fill the queue while the writer is held ----
    std::fs::write(&hold_file, b"hold")?;
    let burst = {
        let client = client.clone();
        let base = base.clone();
        let session = session.clone();
        tokio::spawn(async move {
            for round in 0..75u32 {
                let mut handles = Vec::new();
                for worker in 0..16u32 {
                    let client = client.clone();
                    let base = base.clone();
                    let session = session.clone();
                    handles.push(tokio::spawn(async move {
                        let _ = gateway_probe_call(
                            &client,
                            &base,
                            session.as_deref(),
                            1000 + (round * 16 + worker) as u64,
                            "greet",
                            serde_json::json!({"name": format!("burst-{worker}")}),
                        )
                        .await;
                    }));
                }
                for handle in handles {
                    let _ = handle.await;
                }
            }
        })
    };
    let mut dropped_during = 0u64;
    let mut queue_during = 0u64;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        let status: serde_json::Value = client
            .get(format!("{core_url}/v1/daemon/status"))
            .send()
            .await?
            .json()
            .await?;
        dropped_during = status["data"]["telemetry"]["dropped_total"].as_u64().unwrap_or(0);
        queue_during = status["data"]["telemetry"]["queue_len"].as_u64().unwrap_or(0);
        if dropped_during > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        dropped_during > 0,
        "a held writer must accumulate drops once the 1024 queue fills"
    );
    assert!(
        queue_during > 0,
        "queue occupancy gauge must be observable while records wait"
    );

    // Stop pushing before judging the drain: the workload must be done.
    let _ = burst.await;

    // Release the writer: the queue drains to zero, the cumulative counter
    // never resets.
    std::fs::remove_file(&hold_file)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut dropped_after = dropped_during;
    loop {
        let status: serde_json::Value = client
            .get(format!("{core_url}/v1/daemon/status"))
            .send()
            .await?
            .json()
            .await?;
        let queue = status["data"]["telemetry"]["queue_len"].as_u64().unwrap_or(0);
        dropped_after = status["data"]["telemetry"]["dropped_total"].as_u64().unwrap_or(0);
        if queue == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "queue never drained after the hold was released (dropped={dropped_after})"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        dropped_after >= dropped_during,
        "drop counts are cumulative and monotonic: a drain must not reset them"
    );
    // once quiet, the cumulative counter is stable — instantaneous and
    // cumulative readings are different things
    tokio::time::sleep(Duration::from_secs(1)).await;
    let stable: serde_json::Value = client
        .get(format!("{core_url}/v1/daemon/status"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        stable["data"]["telemetry"]["dropped_total"].as_u64().unwrap_or(0),
        dropped_after,
        "quiet system: the cumulative counter holds still"
    );
    assert_eq!(
        stable["data"]["telemetry"]["queue_len"].as_u64().unwrap_or(0),
        0,
        "baseline: the queue is empty again"
    );

    // ---- separate resource readings with confirmed process attribution ----
    let status: serde_json::Value = client
        .get(format!("{core_url}/v1/daemon/status"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        status["data"]["pid"].as_u64(),
        Some(daemon.pid() as u64),
        "daemon status must attribute to the daemon process itself"
    );
    assert!(
        status["data"]["resources"]["rss_bytes"].as_u64().unwrap_or(0) > 0,
        "daemon RSS reading missing: {status}"
    );
    assert!(
        status["data"]["uptime_s"].as_u64().unwrap_or(0) > 0,
        "daemon uptime must be the real process uptime, not a hardcoded 0"
    );
    let gateway_status: serde_json::Value = client
        .get(format!(
            "{core_url}/gateway/status?port={}",
            gateway.port
        ))
        .send()
        .await?
        .json()
        .await?;
    let gw_pid = gateway_status["data"]["pid"]
        .as_u64()
        .ok_or("gateway status carries no pid")?;
    assert_ne!(
        gw_pid,
        daemon.pid() as u64,
        "gateway reading must attribute to the gateway child, not the daemon"
    );
    assert!(
        gateway_status["data"]["resources"]["rss_bytes"].as_u64().unwrap_or(0) > 0,
        "gateway child RSS reading missing: {gateway_status}"
    );

    // ---- in-flight, per-instance attribution, then the budget verdict ----
    // The fixture stdio server serves tools serially, so every slow branch
    // runs LAST: nothing else may queue behind it.
    let slow_call = {
        let client = client.clone();
        let base = base.clone();
        let session = session.clone();
        tokio::spawn(async move {
            gateway_probe_call(&client, &base, session.as_deref(), 10, "slow", serde_json::json!({"notes": "w"})).await
        })
    };
    let in_flight = poll_until_record(
        &client,
        &core_url,
        "slow",
        15,
        &|record| {
            record["phase"] == "calling_upstream" && record["instance_id"].is_string()
        },
    )
    .await?;
    assert_eq!(
        in_flight["service_name"], "slowpoke",
        "in-flight record must name its instance"
    );

    // ---- slow call terminates via the gateway budget with the code attached ----
    let timed_out = poll_until_record(
        &client,
        &core_url,
        "slow",
        60,
        &|record| record["error_code"] == "call_timed_out",
    )
    .await?;
    assert_eq!(timed_out["phase"], "failed");
    assert_eq!(
        timed_out["instance_id"], in_flight["instance_id"],
        "timeout attributes to the same instance the call went to"
    );
    let _ = slow_call.await;

    // per-instance distinction: the healthy greet and the slow call name
    // different instances
    let records: serde_json::Value = client
        .get(format!("{core_url}/gateway/requests"))
        .send()
        .await?
        .json()
        .await?;
    let greet_instance = records["data"]["requests"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["name"] == "greet" && row["phase"] == "succeeded")
        })
        .and_then(|row| row["instance_id"].as_str())
        .ok_or("no succeeded greet record for the instance distinction")?;
    assert_ne!(
        greet_instance,
        in_flight["instance_id"].as_str().unwrap_or(""),
        "healthy and slow calls must attribute to different instances"
    );

    // ---- recovery correlates with catalog refresh events ----
    let recovery_started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64;
    let disconnect = daemon.daemon_cli(&[
        "disconnect".to_string(),
        "slowpoke".to_string(),
        "--config-path".to_string(),
        config_path.display().to_string(),
    ]);
    assert_success(&disconnect, "disconnect slowpoke");
    let reconnect = daemon.daemon_cli(&[
        "connect".to_string(),
        "slowpoke".to_string(),
        "--config-path".to_string(),
        config_path.display().to_string(),
    ]);
    assert_success(&reconnect, "reconnect slowpoke");
    // A tool-route write is what fires the catalog-refresh event on this
    // path (set_tool_route publishes MCP_TOOLS_CHANGED). The recovery above
    // and this refresh must be alignable in ONE timestamped history.
    let route_put: serde_json::Value = client
        .put(format!(
            "{core_url}/services/demo/tool_routes/greet?scope=store"
        ))
        .json(&serde_json::json!({"display_name": "Greet (probed)"}))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        route_put["success"], true,
        "tool route write must succeed: {route_put}"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let events: serde_json::Value = client
            .get(format!("{core_url}/diagnostics/events?count=500"))
            .send()
            .await?
            .json()
            .await?;
        let entries = events["data"].as_array().cloned().unwrap_or_default();
        let recovery_seen = entries.iter().any(|event| {
            event["event_type"].as_str() == Some("SERVICE_STATE_CHANGED")
                && event["timestamp"]
                    .as_i64()
                    .is_some_and(|ts| ts >= recovery_started - 1_000)
        });
        let refresh_seen = entries.iter().any(|event| {
            event["event_type"].as_str() == Some("MCP_TOOLS_CHANGED")
                && event["timestamp"]
                    .as_i64()
                    .is_some_and(|ts| ts >= recovery_started - 1_000)
        });
        if recovery_seen && refresh_seen {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "recovery and refresh must be correlatable in one history (started \
             {recovery_started}); recovery_seen={recovery_seen} refresh_seen={refresh_seen}; \
             seen: {:?}",
            entries
                .iter()
                .map(|event| format!(
                    "{}@{}",
                    event["event_type"].as_str().unwrap_or("?"),
                    event["timestamp"].as_i64().unwrap_or(0)
                ))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let _ = gateway.shutdown().await;
    Ok(())
}

/// Queue/cancel/recycle readings with TWO instances under a (1 in flight,
/// 1 waiting) window: a slow holder fills the slow instance's window, the
/// next slow call shows the queued phase attributed to that instance while
/// the sibling instance answers untouched, a cancellation of the queued call
/// lands as call_cancelled on the right instance with zero upstream
/// dispatch, cancelling the in-flight holder recycles the slot, and the next
/// call on the same instance is admitted and succeeds.
const QUEUE_WINDOW_APP_CONFIG: &str = "[tool_execution]\nmax_in_flight = 1\nmax_waiting_calls = 1\n";

/// POST a `notifications/cancelled` at the gateway mount within the given
/// session scope; returns the HTTP status (the interception layer answers
/// 202 itself). The session header is mandatory for effect: a session-less
/// cancellation is deliberately zero-signal (RR-04), so a probe that wants
/// the call actually abandoned must name the session it called with.
async fn gateway_probe_cancel(
    client: &reqwest::Client,
    base: &str,
    sid: Option<&str>,
    request_id: u64,
) -> Result<u16, String> {
    let mut request = client
        .post(format!("{base}/mcp"))
        .header("Accept", "application/json")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": request_id}
        }));
    if let Some(sid) = sid {
        request = request.header("Mcp-Session-Id", sid);
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    Ok(response.status().as_u16())
}

#[tokio::test]
async fn diagnostic_readings_show_queue_cancel_and_recycle_per_instance() -> TestResult {
    run_test_with_timeout(
        "diagnostic_readings_show_queue_cancel_and_recycle_per_instance",
        diagnostic_readings_show_queue_cancel_and_recycle_per_instance_inner(),
    )
    .await
}

async fn diagnostic_readings_show_queue_cancel_and_recycle_per_instance_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let witness_dir = temp_dir.join("witness");
    std::fs::create_dir_all(&witness_dir)?;
    // Instance one: strictly-serial controllable-delay upstream (the window
    // under test). Instance two: the healthy fixture, for the sibling
    // distinction while the window is saturated.
    assert_success(
        &run_cli(&window_fixture_add_args(
            "slow-holding",
            &config_path,
            &format!(
                "{}:{}",
                repo_root().join("satellite/python").display(),
                repo_root().join("satellite/cli/tests/fixtures").display()
            ),
            &slow_fixture_script(),
            "slow_echo",
            0,
            "slow-hold",
            &witness_dir,
        )),
        "add slow-holding",
    );
    assert_success(
        &run_cli(&fixture_add_args(&config_path, "demo", &[])),
        "add demo",
    );
    let daemon =
        TestDaemon::start_with_app_config(&["--config-path".to_string(), config_path.display().to_string()], QUEUE_WINDOW_APP_CONFIG)
            .await?;
    let client = reqwest::Client::new();
    let core_url = daemon.core_url();

    daemon.connect_service("slow-holding", "scope=store").await?;
    daemon.connect_service("demo", "scope=store").await?;
    let gateway = spawn_gateway(&daemon, &["--scope".to_string(), "store".to_string()]).await?;
    let base = format!("http://127.0.0.1:{}", gateway.port);
    // One explicit session literal scopes every call and cancel below.
    // A session-less cancellation is deliberately zero-signal (RR-04), so
    // the probe must name the scope it called under for a cancellation to
    // land; the mount here answers session-less, which would leave
    // `gateway_probe_session` at None and every cancel unattributable.
    let session: Option<String> = Some("rr12-queue-probe".to_string());

    // The gateway answers a rejected or cancelled call with an `isError`
    // result whose text is the failure envelope JSON.
    let envelope = |answer: &serde_json::Value| -> Option<(String, String)> {
        if answer["result"]["isError"].as_bool() != Some(true) {
            return None;
        }
        let value: serde_json::Value =
            serde_json::from_str(answer["result"]["content"][0]["text"].as_str()?).ok()?;
        Some((
            value["code"].as_str()?.to_string(),
            value["message"].as_str()?.to_string(),
        ))
    };

    // ---- the holder fills the slow instance's window ----
    let holder = {
        let client = client.clone();
        let base = base.clone();
        let session = session.clone();
        tokio::spawn(async move {
            gateway_probe_call(
                &client,
                &base,
                session.as_deref(),
                101,
                "slow_echo",
                serde_json::json!({"payload": "hold", "ms": 8000}),
            )
            .await
        })
    };
    let holder_in_flight = poll_until_record(
        &client,
        &core_url,
        "slow_echo",
        15,
        &|record| record["phase"] == "calling_upstream" && record["instance_id"].is_string(),
    )
    .await?;
    assert_eq!(
        holder_in_flight["service_name"], "slow-holding",
        "the holder must attribute to the slow instance"
    );
    let slow_instance = holder_in_flight["instance_id"]
        .as_str()
        .ok_or("holder instance id missing")?
        .to_string();
    let holder_call_id = holder_in_flight["call_id"]
        .as_str()
        .ok_or("holder call id missing")?
        .to_string();

    // ---- the next slow call queues, attributed to the same instance ----
    let queued = {
        let client = client.clone();
        let base = base.clone();
        let session = session.clone();
        tokio::spawn(async move {
            gateway_probe_call(
                &client,
                &base,
                session.as_deref(),
                102,
                "slow_echo",
                serde_json::json!({"payload": "queued-one", "ms": 300}),
            )
            .await
        })
    };
    let queued_record = poll_until_record(
        &client,
        &core_url,
        "slow_echo",
        15,
        &|record| {
            record["phase"] == "queued"
                && record["call_id"].as_str() != Some(holder_call_id.as_str())
        },
    )
    .await?;
    assert_eq!(
        queued_record["service_name"], "slow-holding",
        "the queued reading must attribute to the slow instance"
    );
    assert_eq!(
        queued_record["instance_id"].as_str(),
        Some(slow_instance.as_str()),
        "the queued call belongs to the instance it resolved to"
    );
    let queued_call_id = queued_record["call_id"]
        .as_str()
        .ok_or("queued call id missing")?
        .to_string();

    // ---- the sibling instance answers untouched while the window is full ----
    let sibling_answer = gateway_probe_call(
        &client,
        &base,
        session.as_deref(),
        103,
        "greet",
        serde_json::json!({"name": "saturated"}),
    )
    .await?;
    assert_eq!(
        sibling_answer["result"]["content"][0]["text"], "Hello, saturated!",
        "the healthy instance must not care about the slow window: {sibling_answer}"
    );
    let sibling_record = poll_until_record(
        &client,
        &core_url,
        "greet",
        15,
        &|record| record["phase"] == "succeeded",
    )
    .await?;
    assert_ne!(
        sibling_record["instance_id"].as_str(),
        Some(slow_instance.as_str()),
        "healthy and slow instances must attribute separately"
    );

    // ---- cancel the queued call: call_cancelled on the right instance,
    //      and the upstream never sees it ----
    let status = gateway_probe_cancel(&client, &base, session.as_deref(), 102).await?;
    assert_eq!(status, 202, "the gateway must acknowledge the cancellation");
    let queued_answer = queued
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("queued call should answer after cancel: {error}"))?;
    let (code, message) =
        envelope(&queued_answer).ok_or("a cancelled call must answer an error envelope")?;
    assert_eq!(code, "call_cancelled", "cancel envelope code: {message}");
    assert!(
        message.contains("waiting for an instance slot")
            && message.contains("no upstream call was dispatched"),
        "a queued-cancel envelope must name the abandoned state: {message}"
    );
    let queued_terminal = poll_until_record(
        &client,
        &core_url,
        "slow_echo",
        15,
        &|record| {
            record["call_id"] == queued_call_id.as_str() && record["error_code"] == "call_cancelled"
        },
    )
    .await?;
    assert_eq!(queued_terminal["phase"], "failed");
    assert_eq!(
        queued_terminal["instance_id"].as_str(),
        Some(slow_instance.as_str()),
        "the cancellation record must attribute to the queued call's own instance"
    );
    let (dispatched_total, _) = window_witness_totals(&witness_dir);
    assert_eq!(
        dispatched_total, 1,
        "only the holder may have reached the upstream; a cancelled queued call dispatches nothing"
    );

    // ---- cancel the in-flight holder: same vocabulary, same instance ----
    let status = gateway_probe_cancel(&client, &base, session.as_deref(), 101).await?;
    assert_eq!(status, 202);
    let holder_answer = holder
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("holder call should answer after cancel: {error}"))?;
    let (code, message) =
        envelope(&holder_answer).ok_or("a cancelled holder must answer an error envelope")?;
    assert_eq!(code, "call_cancelled", "holder cancel envelope code: {message}");
    assert!(
        message.contains("the dispatched upstream call was abandoned"),
        "an in-flight-cancel envelope must name the abandoned dispatch: {message}"
    );
    let holder_terminal = poll_until_record(
        &client,
        &core_url,
        "slow_echo",
        15,
        &|record| {
            record["call_id"] == holder_call_id.as_str() && record["error_code"] == "call_cancelled"
        },
    )
    .await?;
    assert_eq!(
        holder_terminal["instance_id"].as_str(),
        Some(slow_instance.as_str()),
        "the in-flight cancellation must attribute to the holder's own instance"
    );

    // ---- the recycled window admits the next call on the same instance ----
    let fresh = tokio::time::timeout(Duration::from_secs(20), async {
        gateway_probe_call(
            &client,
            &base,
            session.as_deref(),
            104,
            "slow_echo",
            serde_json::json!({"payload": "fresh", "ms": 300}),
        )
        .await
    })
    .await
    .map_err(|_| "a freed window must admit the next call promptly (permit leaked?)".to_string())?
    .map_err(|error| format!("fresh call failed: {error}"))?;
    if let Some((code, message)) = envelope(&fresh) {
        panic!(
            "the recycled window must admit the fresh call, got {code}: {message}"
        );
    }
    let fresh_record = poll_until_record(
        &client,
        &core_url,
        "slow_echo",
        15,
        &|record| {
            record["phase"] == "succeeded"
                && record["instance_id"].as_str() == Some(slow_instance.as_str())
        },
    )
    .await?;
    assert_eq!(
        fresh_record["error_code"], serde_json::Value::Null,
        "the post-recycle call must carry no failure code"
    );
    let (dispatched_total, peak) = window_witness_totals(&witness_dir);
    assert_eq!(
        dispatched_total, 2,
        "the upstream saw exactly the holder and the fresh call (the cancelled queue entry never arrived)"
    );
    assert_eq!(
        peak, 1,
        "the serial upstream serves one call at a time"
    );

    let _ = gateway.shutdown().await;
    Ok(())
}

fn fixture_add_args(
    config_path: &Path,
    service_name: &str,
    extra_env: &[(&str, String)],
) -> Vec<String> {
    let pythonpath = format!(
        "{}:{}",
        repo_root().join("satellite/python").display(),
        repo_root().join("satellite/cli/tests/fixtures").display()
    );
    let mut args = vec![
        "add".to_string(),
        service_name.to_string(),
        "--config-path".to_string(),
        config_path.display().to_string(),
        "--transport".to_string(),
        "stdio".to_string(),
        "--env".to_string(),
        format!("PYTHONPATH={pythonpath}"),
    ];
    for (key, value) in extra_env {
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    args.push("--".to_string());
    args.push("python3".to_string());
    args.push(fixture_script().display().to_string());
    args
}

fn fixture_add_agent_args(
    config_path: &Path,
    service_name: &str,
    agent_id: &str,
    extra_env: &[(&str, String)],
) -> Vec<String> {
    let mut args = fixture_add_args(config_path, service_name, extra_env);
    args.splice(
        2..2,
        [
            "--scope".to_string(),
            "agent".to_string(),
            "--agent".to_string(),
            agent_id.to_string(),
        ],
    );
    args
}

fn call_args(arguments: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    arguments.as_object().cloned().unwrap()
}

#[tokio::test]
async fn gateway_search_flag_off_exposes_no_helper_names() -> TestResult {
    run_test_with_timeout(
        "gateway_search_flag_off_exposes_no_helper_names",
        gateway_search_flag_off_exposes_no_helper_names_inner(),
    )
    .await
}

async fn gateway_search_flag_off_exposes_no_helper_names_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_args(&config_path, "demo", &[])),
        "add demo",
    );

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("demo", "scope=store").await?;
    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "search-off gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    let names: Vec<String> = client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(names, vec!["greet".to_string()]);

    // With the flag off the helper names are not declared and not
    // dispatchable — a hand-written call falls through to unknown-tool.
    for helper in ["search_tools", "search_prompt", "search_resource"] {
        let error = client
            .call_tool(
                CallToolRequestParams::new(helper)
                    .with_arguments(call_args(serde_json::json!({"query": "greet"}))),
            )
            .await;
        assert!(error.is_err(), "inactive {helper} must be an unknown tool");
    }

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_search_helpers_activate_per_kind() -> TestResult {
    run_test_with_timeout(
        "gateway_search_helpers_activate_per_kind",
        gateway_search_helpers_activate_per_kind_inner(),
    )
    .await
}

/// Acceptance vector (tools, prompts, resources, templates) = (9, 10, 6, 4):
/// only search_prompt and search_resource may appear, and a hot search never
/// touches the upstream.
async fn gateway_search_helpers_activate_per_kind_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let call_log_path = temp_dir.join("fixture-calls.log");
    assert_success(
        &run_cli(&fixture_add_args(
            &config_path,
            "demo",
            &[
                ("MCPSTORE_FIXTURE_EXTRA_TOOLS", "8".to_string()),
                ("MCPSTORE_FIXTURE_EXTRA_PROMPTS", "9".to_string()),
                ("MCPSTORE_FIXTURE_EXTRA_RESOURCES", "5".to_string()),
                ("MCPSTORE_FIXTURE_TEMPLATES", "4".to_string()),
                (
                    "MCPSTORE_FIXTURE_CALL_LOG",
                    call_log_path.display().to_string(),
                ),
            ],
        )),
        "add demo",
    );

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("demo", "scope=store").await?;
    let gateway_child = spawn_gateway(&daemon, &["--expose-search-tools".to_string()]).await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "search gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    // Cold mount: only the tools snapshot is known, no helper may appear.
    let names: Vec<String> = client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    let mut business = names.clone();
    business.sort();
    assert_eq!(
        business,
        (0..8)
            .map(|index| format!("extra_tool_{index}"))
            .chain(["greet".to_string()])
            .collect::<Vec<_>>()
    );

    // Complete native pages publish the discovery rows: 10 prompts activate
    // search_prompt; 6 resources + 4 templates activate search_resource. Nine
    // tools stay below the threshold, so search_tools never appears.
    assert_eq!(client.list_all_prompts().await?.len(), 10);
    assert_eq!(client.list_all_resources().await?.len(), 6);
    assert_eq!(client.list_all_resource_templates().await?.len(), 4);
    let names: Vec<String> = client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    let mut expected = business.clone();
    expected.push("search_prompt".to_string());
    expected.push("search_resource".to_string());
    expected.sort();
    assert_eq!(names, expected);

    // search_prompt: prompt hit carries the public name and no unknownKinds.
    let hit = client
        .call_tool(
            CallToolRequestParams::new("search_prompt").with_arguments(call_args(
                serde_json::json!({"query": "extra prompt three"}),
            )),
        )
        .await?;
    let structured = hit.structured_content.expect("structured payload");
    assert_eq!(structured["items"][0]["kind"], "prompt");
    assert_eq!(structured["items"][0]["name"], "extra_prompt_3");
    assert_eq!(structured["unknownKinds"], serde_json::json!([]));

    // limit is honored, misses stay empty.
    let limited = client
        .call_tool(
            CallToolRequestParams::new("search_prompt")
                .with_arguments(call_args(serde_json::json!({"query": "extra", "limit": 2}))),
        )
        .await?;
    assert!(
        limited.structured_content.expect("structured payload")["items"]
            .as_array()
            .expect("items array")
            .len()
            <= 2
    );
    let miss = client
        .call_tool(
            CallToolRequestParams::new("search_prompt").with_arguments(call_args(
                serde_json::json!({"query": "zzzznothingmatchesthis"}),
            )),
        )
        .await?;
    assert!(
        miss.structured_content.expect("structured payload")["items"]
            .as_array()
            .expect("items array")
            .is_empty()
    );

    // search_resource: a concrete resource hit is readable through its
    // returned public uri; a template hit reports uriTemplate only.
    let resource_hit = client
        .call_tool(
            CallToolRequestParams::new("search_resource")
                .with_arguments(call_args(serde_json::json!({"query": "readme"}))),
        )
        .await?;
    let structured = resource_hit.structured_content.expect("structured payload");
    assert_eq!(structured["items"][0]["kind"], "resource");
    let uri = structured["items"][0]["uri"]
        .as_str()
        .expect("resource uri")
        .to_string();
    let read = client
        .read_resource(ReadResourceRequestParams::new(uri))
        .await?;
    match &read.contents[0] {
        ResourceContents::TextResourceContents { text, .. } => {
            assert_eq!(text, "This is the MCPStore fixture resource.");
        }
        other => panic!("unexpected resource content: {other:?}"),
    }
    let template_hit = client
        .call_tool(
            CallToolRequestParams::new("search_resource")
                .with_arguments(call_args(serde_json::json!({"query": "template 2"}))),
        )
        .await?;
    let structured = template_hit.structured_content.expect("structured payload");
    assert_eq!(structured["items"][0]["kind"], "resource_template");
    assert!(structured["items"][0].get("uriTemplate").is_some());

    // Below-threshold search_tools is not dispatchable.
    let error = client
        .call_tool(
            CallToolRequestParams::new("search_tools")
                .with_arguments(call_args(serde_json::json!({"query": "greet"}))),
        )
        .await;
    assert!(error.is_err(), "9 tools must not activate search_tools");

    // Strict input contract: retired top_k and a foreign session key are
    // both invalid_params, never silently tolerated.
    for bad in [
        serde_json::json!({"query": "x", "top_k": 3}),
        serde_json::json!({"query": "", "limit": 0}),
        serde_json::json!({"query": "x", "_mcpstore_session_key": "store:elsewhere"}),
    ] {
        let error = client
            .call_tool(CallToolRequestParams::new("search_prompt").with_arguments(call_args(bad)))
            .await;
        assert!(
            error.is_err(),
            "invalid arguments must be rejected: {error:?}"
        );
    }

    // Zero extra upstream access from hot searches: the fixture logs every
    // tool/prompt/resource invocation, and none of the searches may add lines.
    // 50 iterations × 2 kinds = the 100 hot searches the acceptance calls for.
    let log_before = std::fs::read_to_string(&call_log_path).unwrap_or_default();
    for _ in 0..50 {
        client
            .call_tool(
                CallToolRequestParams::new("search_prompt")
                    .with_arguments(call_args(serde_json::json!({"query": "explain"}))),
            )
            .await?;
        client
            .call_tool(
                CallToolRequestParams::new("search_resource")
                    .with_arguments(call_args(serde_json::json!({"query": "extra resource"}))),
            )
            .await?;
    }
    let log_after = std::fs::read_to_string(&call_log_path).unwrap_or_default();
    assert_eq!(
        log_before, log_after,
        "search helpers must not invoke any upstream tool/prompt/resource"
    );

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_search_tools_helper_needs_ten_tools() -> TestResult {
    run_test_with_timeout(
        "gateway_search_tools_helper_needs_ten_tools",
        gateway_search_tools_helper_needs_ten_tools_inner(),
    )
    .await
}

/// Same fixture at (10, 10, 6, 4): all three helpers appear, and a hit tool
/// name round-trips through tools/call.
async fn gateway_search_tools_helper_needs_ten_tools_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_args(
            &config_path,
            "demo",
            &[
                ("MCPSTORE_FIXTURE_EXTRA_TOOLS", "9".to_string()),
                ("MCPSTORE_FIXTURE_EXTRA_PROMPTS", "9".to_string()),
                ("MCPSTORE_FIXTURE_EXTRA_RESOURCES", "5".to_string()),
                ("MCPSTORE_FIXTURE_TEMPLATES", "4".to_string()),
            ],
        )),
        "add demo",
    );

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("demo", "scope=store").await?;
    let gateway_child = spawn_gateway(&daemon, &["--expose-search-tools".to_string()]).await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "search gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    assert_eq!(client.list_all_prompts().await?.len(), 10);
    assert_eq!(client.list_all_resources().await?.len(), 6);
    assert_eq!(client.list_all_resource_templates().await?.len(), 4);

    let hit = client
        .call_tool(
            CallToolRequestParams::new("search_tools")
                .with_arguments(call_args(serde_json::json!({"query": "extra tool four"}))),
        )
        .await?;
    let structured = hit.structured_content.expect("structured payload");
    assert_eq!(structured["items"][0]["kind"], "tool");
    let name = structured["items"][0]["name"]
        .as_str()
        .expect("tool name")
        .to_string();
    assert_eq!(name, "extra_tool_4");

    // The hit name is a normal public tool name.
    let result = client
        .call_tool(
            CallToolRequestParams::new(name.clone())
                .with_arguments(call_args(serde_json::json!({"query": "Search"}))),
        )
        .await?;
    assert_eq!(
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.as_str()),
        Some("extra tool 4: Search")
    );

    // All three helpers are now declared.
    let names: Vec<String> = client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    for helper in ["search_tools", "search_prompt", "search_resource"] {
        assert!(
            names.contains(&helper.to_string()),
            "{helper} must be declared"
        );
    }

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_search_collision_suppresses_helper_but_keeps_business_tool() -> TestResult {
    run_test_with_timeout(
        "gateway_search_collision_suppresses_helper_but_keeps_business_tool",
        gateway_search_collision_suppresses_helper_but_keeps_business_tool_inner(),
    )
    .await
}

/// A real upstream tool named search_tools owns the name: the helper stays
/// suppressed (recorded as a projection issue), the business tool keeps
/// routing upstream, and the other helpers keep working.
async fn gateway_search_collision_suppresses_helper_but_keeps_business_tool_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_args(
            &config_path,
            "demo",
            &[
                ("MCPSTORE_FIXTURE_EXTRA_TOOLS", "8".to_string()),
                ("MCPSTORE_FIXTURE_COLLISION", "1".to_string()),
                ("MCPSTORE_FIXTURE_EXTRA_PROMPTS", "9".to_string()),
                ("MCPSTORE_FIXTURE_EXTRA_RESOURCES", "5".to_string()),
                ("MCPSTORE_FIXTURE_TEMPLATES", "4".to_string()),
            ],
        )),
        "add demo",
    );

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("demo", "scope=store").await?;
    let gateway_child = spawn_gateway(&daemon, &["--expose-search-tools".to_string()]).await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "collision gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    assert_eq!(client.list_all_prompts().await?.len(), 10);
    assert_eq!(client.list_all_resources().await?.len(), 6);
    assert_eq!(client.list_all_resource_templates().await?.len(), 4);

    let names: Vec<String> = client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(
        names.iter().filter(|name| *name == "search_tools").count(),
        1,
        "exactly one search_tools may be declared (the business tool)"
    );
    assert!(names.contains(&"search_prompt".to_string()));
    assert!(names.contains(&"search_resource".to_string()));

    // The business tool keeps its name and routes upstream.
    let result = client
        .call_tool(
            CallToolRequestParams::new("search_tools")
                .with_arguments(call_args(serde_json::json!({"query": "mine"}))),
        )
        .await?;
    assert_eq!(
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.as_str()),
        Some("upstream search_tools: mine")
    );

    // The suppression is visible as a projection issue on the mount.
    let projection: serde_json::Value = reqwest::Client::new()
        .get(format!(
            "http://127.0.0.1:{}/projection",
            gateway_child.port
        ))
        .send()
        .await?
        .json()
        .await?;
    let suppressed = serde_json::to_string(&projection)?;
    assert!(
        suppressed.contains("SearchHelperSuppressed"),
        "projection must record the suppressed helper: {suppressed}"
    );

    // The other two helpers still search their own kinds.
    let hit = client
        .call_tool(
            CallToolRequestParams::new("search_prompt")
                .with_arguments(call_args(serde_json::json!({"query": "extra prompt one"}))),
        )
        .await?;
    assert_eq!(
        hit.structured_content.expect("structured payload")["items"][0]["name"],
        "extra_prompt_1"
    );

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_search_partial_scope_never_publishes_and_mounts_stay_isolated() -> TestResult {
    run_test_with_timeout(
        "gateway_search_partial_scope_never_publishes_and_mounts_stay_isolated",
        gateway_search_partial_scope_never_publishes_and_mounts_stay_isolated_inner(),
    )
    .await
}

/// A scope page that skipped a failed instance is partial and never publishes
/// as the catalog — no helper may appear even though 10 prompts are visible.
/// A daemon serves one gateway face at a time, so the instance mount over the
/// healthy service starts afterwards: a fresh mount has zero discovery rows
/// (nothing leaks in from the scope face) and publishes search_prompt only
/// from its own complete page.
async fn gateway_search_partial_scope_never_publishes_and_mounts_stay_isolated_inner() -> TestResult
{
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_args(
            &config_path,
            "demo",
            &[("MCPSTORE_FIXTURE_EXTRA_PROMPTS", "9".to_string())],
        )),
        "add demo",
    );
    // Registered but never connectable: the scope page over it must skip it.
    let dead_args = vec![
        "add".to_string(),
        "dead".to_string(),
        "--config-path".to_string(),
        config_path.display().to_string(),
        "--transport".to_string(),
        "stdio".to_string(),
        "--".to_string(),
        "definitely-not-a-real-binary-xyz".to_string(),
    ];
    assert_success(&run_cli(&dead_args), "add dead");

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("demo", "scope=store").await?;

    // Scope mount over {demo, dead}: every prompt/resource page skips the
    // dead instance, so no discovery row may ever publish.
    let scope_child = spawn_gateway(&daemon, &["--expose-search-tools".to_string()]).await?;
    let scope_url = format!("http://127.0.0.1:{}/mcp", scope_child.port);
    let scope_client = match connect_http_client(&scope_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = scope_child.shutdown().await;
            return Err(format!(
                "scope gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };
    assert_eq!(scope_client.list_all_prompts().await?.len(), 10);
    assert_eq!(scope_client.list_all_resources().await?.len(), 1);
    assert_eq!(scope_client.list_all_resource_templates().await?.len(), 0);
    let names: Vec<String> = scope_client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(names, vec!["greet".to_string()]);
    for helper in ["search_tools", "search_prompt", "search_resource"] {
        let error = scope_client
            .call_tool(
                CallToolRequestParams::new(helper)
                    .with_arguments(call_args(serde_json::json!({"query": "greet"}))),
            )
            .await;
        assert!(error.is_err(), "partial scope must never activate {helper}");
    }
    scope_client.cancel().await?;
    let _ = scope_child.shutdown().await;

    // Instance mount over the same daemon, same healthy service. Cold start:
    // a fresh mount owns zero discovery rows — no helper may pre-exist.
    let instance_id = ServiceInstanceKey::new("demo", ScopeRef::Store).instance_id();
    let instance_child = spawn_gateway(
        &daemon,
        &[
            "--instance-id".to_string(),
            instance_id.to_string(),
            "--expose-search-tools".to_string(),
        ],
    )
    .await?;
    let instance_url = format!("http://127.0.0.1:{}/mcp", instance_child.port);
    let instance_client = match connect_http_client(&instance_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = instance_child.shutdown().await;
            return Err(format!(
                "instance gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };
    let cold: Vec<String> = instance_client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(cold, vec!["greet".to_string()]);

    // Its own complete prompt page publishes search_prompt; the other kinds
    // stay below threshold.
    assert_eq!(instance_client.list_all_prompts().await?.len(), 10);
    let names: Vec<String> = instance_client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert!(
        names.contains(&"search_prompt".to_string()),
        "instance mount with a complete prompt page must activate search_prompt"
    );
    assert!(!names.contains(&"search_tools".to_string()));
    assert!(!names.contains(&"search_resource".to_string()));
    let hit = instance_client
        .call_tool(
            CallToolRequestParams::new("search_prompt")
                .with_arguments(call_args(serde_json::json!({"query": "greet"}))),
        )
        .await?;
    assert_eq!(
        hit.structured_content.expect("structured payload")["items"]
            .as_array()
            .expect("items array")
            .len(),
        0,
        "prompt catalog has no greet entry; an empty hit is correct"
    );

    instance_client.cancel().await?;
    let _ = instance_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_command_exposes_agent_scope_over_stdio() -> TestResult {
    run_test_with_timeout(
        "gateway_command_exposes_agent_scope_over_stdio",
        gateway_command_exposes_agent_scope_over_stdio_inner(),
    )
    .await
}

async fn gateway_command_exposes_agent_scope_over_stdio_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let pythonpath = format!(
        "{}:{}",
        repo_root().join("satellite/python").display(),
        repo_root().join("satellite/cli/tests/fixtures").display()
    );
    let fixture = fixture_script();

    let add_args = vec![
        "add".to_string(),
        "demo".to_string(),
        "--scope".to_string(),
        "agent".to_string(),
        "--agent".to_string(),
        "agent-a".to_string(),
        "--config-path".to_string(),
        config_path.display().to_string(),
        "--transport".to_string(),
        "stdio".to_string(),
        "--env".to_string(),
        format!("PYTHONPATH={pythonpath}"),
        "--".to_string(),
        "python3".to_string(),
        fixture.display().to_string(),
    ];
    let add_stdout = assert_success(&run_cli(&add_args), "add");
    assert!(add_stdout.contains("[Success] Service added: demo"));
    let tool_name = "greet".to_string();

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon
        .connect_service("demo", "scope=agent&agent_id=agent-a")
        .await?;
    let gateway_child = spawn_gateway(
        &daemon,
        &[
            "--scope".to_string(),
            "agent".to_string(),
            "--agent".to_string(),
            "agent-a".to_string(),
        ],
    )
    .await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "agent scope gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    let tools = client.list_all_tools().await?;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name.as_ref(), tool_name);

    let resources = client.list_all_resources().await?;
    assert_eq!(resources.len(), 1);
    assert!(resources[0].uri.starts_with("mcpstore://gateway/"));
    assert!(resources[0].uri.ends_with("fixture:%2F%2Fdocs%2Freadme"));

    let prompts = client.list_all_prompts().await?;
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "explain");

    let prompt = client
        .get_prompt(
            GetPromptRequestParams::new("explain").with_arguments(
                serde_json::json!({"topic": "agent"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await?;
    assert_eq!(prompt.messages.len(), 1);
    match &prompt.messages[0].content {
        ContentBlock::Text(text) => {
            assert_eq!(text.text, "Explain agent via fixture prompt.");
        }
        other => panic!("unexpected prompt content: {other:?}"),
    }

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_command_exposes_store_tools_over_streamable_http() -> TestResult {
    run_test_with_timeout(
        "gateway_command_exposes_store_tools_over_streamable_http",
        gateway_command_exposes_store_tools_over_streamable_http_inner(),
    )
    .await
}

async fn gateway_command_exposes_store_tools_over_streamable_http_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let pythonpath = format!(
        "{}:{}",
        repo_root().join("satellite/python").display(),
        repo_root().join("satellite/cli/tests/fixtures").display()
    );
    let fixture = fixture_script();

    let add_args = vec![
        "add".to_string(),
        "demo".to_string(),
        "--config-path".to_string(),
        config_path.display().to_string(),
        "--transport".to_string(),
        "stdio".to_string(),
        "--env".to_string(),
        format!("PYTHONPATH={pythonpath}"),
        "--".to_string(),
        "python3".to_string(),
        fixture.display().to_string(),
    ];
    let add_stdout = assert_success(&run_cli(&add_args), "add");
    assert!(add_stdout.contains("[Success] Service added: demo"));
    let tool_name = "greet".to_string();

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("demo", "scope=store").await?;
    let gateway_child = spawn_gateway(&daemon, &[]).await?;

    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let details = gateway_child.shutdown().await;
            return Err(format!(
                "streamable-http gateway handshake failed: {error}; stop response:\n{details}"
            )
            .into());
        }
    };

    let tools = client.list_all_tools().await?;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name.as_ref(), tool_name);

    let resources = client.list_all_resources().await?;
    assert_eq!(resources.len(), 1);
    let resource_uri = resources[0].uri.clone();
    assert!(resource_uri.starts_with("mcpstore://gateway/"));
    assert!(
        resource_uri.ends_with("fixture:%2F%2Fdocs%2Freadme"),
        "unexpected aggregate URI: {resource_uri}"
    );

    let resource_templates = client.list_all_resource_templates().await?;
    assert!(resource_templates.is_empty());

    let resource = client
        .read_resource(ReadResourceRequestParams::new(resource_uri))
        .await?;
    assert_eq!(resource.contents.len(), 1);
    match &resource.contents[0] {
        ResourceContents::TextResourceContents { text, .. } => {
            assert_eq!(text, "This is the MCPStore fixture resource.");
        }
        other => panic!("unexpected resource content: {other:?}"),
    }

    let prompts = client.list_all_prompts().await?;
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "explain");

    let prompt = client
        .get_prompt(
            GetPromptRequestParams::new("explain").with_arguments(
                serde_json::json!({"topic": "http"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await?;
    assert_eq!(prompt.messages.len(), 1);
    match &prompt.messages[0].content {
        ContentBlock::Text(text) => {
            assert_eq!(text.text, "Explain http via fixture prompt.");
        }
        other => panic!("unexpected prompt content: {other:?}"),
    }

    let args: serde_json::Map<String, serde_json::Value> =
        serde_json::from_value(serde_json::json!({"name": "Rust"}))?;
    let result = client
        .call_tool(CallToolRequestParams::new(tool_name).with_arguments(args))
        .await?;
    let text = result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.as_str())
        .expect("expected text result");
    assert_eq!(text, "Hello, Rust!");

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

/// Tool names currently served by a gateway mount, as an MCP client sees them.
async fn mount_tool_names(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let tools = client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    Ok(tools)
}

/// Poll until the mount's tool set equals `expected`, returning the last seen
/// set once the deadline passes (so a failed assert shows the actual tools).
async fn wait_for_mount_tools(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    expected: &[String],
    seconds: u64,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    loop {
        let tools = mount_tool_names(client).await?;
        if tools.as_slice() == expected || tokio::time::Instant::now() >= deadline {
            return Ok(tools);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn gateway_client_mount_scope_isolation_and_live_lifecycle() -> TestResult {
    run_test_with_timeout(
        "gateway_client_mount_scope_isolation_and_live_lifecycle",
        gateway_client_mount_scope_isolation_and_live_lifecycle_inner(),
    )
    .await
}

/// User contract for a wired `/mcp/claude` client mount on an isolated daemon:
/// it starts empty; a store-scoped instance of the same service name never
/// leaks into it; connecting the agent:claude instance publishes its tools
/// live; disconnecting that instance empties the mount again — all without
/// restarting the gateway or daemon.
async fn gateway_client_mount_scope_isolation_and_live_lifecycle_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");

    // Both scopes register the same service name with distinct tool sets:
    // the store instance carries one extra tool, so a cross-scope leak would
    // change the mount's tool set, not just its size.
    assert_success(
        &run_cli(&fixture_add_args(
            &config_path,
            "demo",
            &[("MCPSTORE_FIXTURE_EXTRA_TOOLS", "1".to_string())],
        )),
        "add store demo",
    );
    assert_success(
        &run_cli(&fixture_add_agent_args(&config_path, "demo", "claude", &[("MCPSTORE_FIXTURE_EXTRA_TOOLS", "0".to_string())])),
        "add agent demo",
    );

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;

    // Wired ledger beside the app config. Only client_id and the timestamp
    // are real ledger fields: the mount scope is always agent:<client_id>
    // and expose defaults to all-off.
    let ledger = serde_json::json!({
        "entries": [{ "client_id": "claude", "applied_at_unix_ms": 0 }]
    });
    std::fs::write(
        temp_dir.join("gateway-wired.json"),
        serde_json::to_vec_pretty(&ledger)?,
    )?;

    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let mount_url = format!("http://127.0.0.1:{}/mcp/claude", gateway_child.port);
    let client = match connect_http_client(&mount_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "client mount handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    // Isolated daemon, nothing connected: the wired mount serves an empty
    // catalog (it exists — the handshake succeeded — and lists nothing).
    assert_eq!(
        mount_tool_names(&client).await?,
        Vec::<String>::new(),
        "wired /mcp/claude must start empty on an isolated daemon"
    );

    // Connecting the same-named store instance must not leak into the mount.
    daemon.connect_service("demo", "scope=store").await?;
    assert_eq!(
        mount_tool_names(&client).await?,
        Vec::<String>::new(),
        "store-scoped demo must not leak into agent mount /mcp/claude"
    );

    // agent:claude connect publishes exactly greet — live. extra_tool_0 from
    // the same-named store instance must stay hidden.
    daemon
        .connect_service("demo", "scope=agent&agent_id=claude")
        .await?;
    let tools = wait_for_mount_tools(&client, &["greet".to_string()], 15).await?;
    assert_eq!(
        tools,
        vec!["greet".to_string()],
        "agent:claude connect must publish exactly greet on /mcp/claude; the mount catalog is \
         event-driven, so connect's tool sync must invalidate the snapshot built before the connect"
    );
    let result = client
        .call_tool(
            CallToolRequestParams::new("greet")
                .with_arguments(call_args(serde_json::json!({"name": "Mount"}))),
        )
        .await?;
    assert_eq!(
        result
            .content
            .first()
            .and_then(ContentBlock::as_text)
            .map(|text| text.text.as_str()),
        Some("Hello, Mount!")
    );

    // Disconnect empties the mount live: same gateway process, same daemon.
    let response = reqwest::Client::new()
        .post(format!(
            "{}/services/demo/disconnect?scope=agent&agent_id=claude",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "disconnect rejected: {}",
        response.text().await.unwrap_or_default()
    );
    let tools = wait_for_mount_tools(&client, &[], 20).await?;
    assert_eq!(
        tools,
        Vec::<String>::new(),
        "disconnect must remove agent:claude tools from /mcp/claude without a restart"
    );

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

/// One isolated daemon per test. Gateway children are owned by this daemon;
/// dropping the fixture stops its gateways and kills only that daemon, never
/// the user's real one.
// ---- Execution window (R05-A): per-instance capacity, explicit busy result ----

fn window_result_text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.to_string())
        .unwrap_or_default()
}

/// The gateway surfaces a rejected call as an `isError` result whose text is
/// the failure envelope JSON (`llm_error_result`), not as a JSON-RPC error.
fn window_busy_envelope(result: &rmcp::model::CallToolResult) -> Option<(String, String)> {
    if result.is_error != Some(true) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&window_result_text(result)).ok()?;
    let code = value["code"].as_str()?.to_string();
    let message = value["message"].as_str()?.to_string();
    Some((code, message))
}

fn window_echo_payload(result: &rmcp::model::CallToolResult) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(&window_result_text(result)).ok()?;
    value["payload"].as_str().map(ToString::to_string)
}

/// Witness totals across every fixture process that wrote into the dir:
/// (dispatched tool calls, peak concurrent in-flight).
fn window_witness_totals(witness_dir: &Path) -> (usize, usize) {
    let mut total = 0;
    let mut max_in_flight = 0;
    for entry in std::fs::read_dir(witness_dir).expect("witness dir") {
        let path = entry.expect("witness entry").path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let state: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path).expect("witness file"),
        )
        .expect("witness json");
        total += state["total_calls"].as_u64().unwrap_or(0) as usize;
        max_in_flight = max_in_flight.max(state["max_in_flight"].as_u64().unwrap_or(0) as usize);
    }
    (total, max_in_flight)
}

/// Witness states per fixture pid: `{pid: {total_calls, max_in_flight, ...}}`.
fn window_witness_by_pid(witness_dir: &Path) -> std::collections::HashMap<u64, serde_json::Value> {
    let mut states = std::collections::HashMap::new();
    for entry in std::fs::read_dir(witness_dir).expect("witness dir") {
        let path = entry.expect("witness entry").path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let state: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&path).expect("witness file"),
        )
        .expect("witness json");
        let pid = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.strip_prefix("witness-"))
            .and_then(|pid| pid.parse::<u64>().ok())
            .expect("witness file named witness-<pid>.json");
        states.insert(pid, state);
    }
    states
}

fn window_fixture_add_args(
    service_name: &str,
    config_path: &Path,
    pythonpath: &str,
    fixture: &Path,
    tool_name: &str,
    slow_ms: u64,
    scope_tag: &str,
    witness_dir: &Path,
) -> Vec<String> {
    vec![
        "add".to_string(),
        service_name.to_string(),
        "--config-path".to_string(),
        config_path.display().to_string(),
        "--transport".to_string(),
        "stdio".to_string(),
        "--env".to_string(),
        format!("PYTHONPATH={pythonpath}"),
        "--env".to_string(),
        format!("TOOL_NAME={tool_name}"),
        "--env".to_string(),
        format!("SLOW_MS={slow_ms}"),
        "--env".to_string(),
        format!("SCOPE_TAG={scope_tag}"),
        "--env".to_string(),
        format!("WITNESS_DIR={}", witness_dir.display()),
        "--".to_string(),
        "python3".to_string(),
        fixture.display().to_string(),
    ]
}

const WINDOW_APP_CONFIG: &str =
    "[tool_execution]\nmax_in_flight = 1\nmax_waiting_calls = 1\n";

#[tokio::test]
async fn execution_window_rejects_beyond_capacity_with_a_busy_result() -> TestResult {
    run_test_with_timeout(
        "execution_window_rejects_beyond_capacity_with_a_busy_result",
        execution_window_rejects_beyond_capacity_with_a_busy_result_inner(),
    )
    .await
}

async fn execution_window_rejects_beyond_capacity_with_a_busy_result_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let pythonpath = format!(
        "{}:{}",
        repo_root().join("satellite/python").display(),
        repo_root().join("satellite/cli/tests/fixtures").display()
    );
    let fixture = slow_fixture_script();
    let witness_dir = temp_dir.join("witness");
    std::fs::create_dir_all(&witness_dir)?;

    let add_args = window_fixture_add_args(
        "win-svc",
        &config_path,
        &pythonpath,
        &fixture,
        "slow_echo",
        1000,
        "win-a",
        &witness_dir,
    );
    assert_success(&run_cli(&add_args), "add win-svc");

    let store_args = vec!["--config-path".to_string(), config_path.display().to_string()];
    let daemon = TestDaemon::start_with_app_config(&store_args, WINDOW_APP_CONFIG).await?;
    daemon.connect_service("win-svc", "scope=store").await?;
    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let client =
        connect_http_client(&format!("http://127.0.0.1:{}/mcp", gateway_child.port)).await?;

    // The mount must expose the fixture tool before any call is attempted.
    let mounted: Vec<String> = client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(
        mounted,
        vec!["slow_echo".to_string()],
        "store mount must expose the fixture tool, got {mounted:?}"
    );

    // Four callers hit one serial upstream with a (1 in flight, 1 waiting)
    // window: exactly one rides in flight, one parks, two get the explicit
    // busy result instead of an invisible queue.
    let payloads: Vec<String> = (0..4).map(|index| format!("p{index}")).collect();
    let calls: Vec<_> = payloads
        .iter()
        .map(|payload| {
            client.call_tool(
                CallToolRequestParams::new("slow_echo").with_arguments(
                    serde_json::json!({ "payload": payload })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
        })
        .collect();
    let results = futures_util::future::join_all(calls).await;

    let mut busy = Vec::new();
    let mut echoed = Vec::new();
    for (payload, result) in payloads.iter().zip(results.iter()) {
        let result = result.as_ref().expect("gateway always answers with a result");
        match window_busy_envelope(result) {
            Some((code, message)) => busy.push((code, message)),
            None => {
                let echoed_payload = window_echo_payload(result)
                    .unwrap_or_else(|| panic!("ok result must echo its payload: {result:?}"));
                assert_eq!(
                    &echoed_payload, payload,
                    "the echo must round-trip the caller's own payload"
                );
                echoed.push(echoed_payload);
            }
        }
    }
    assert_eq!(
        busy.len(),
        2,
        "exactly two callers must be rejected busy, got {busy:?} (echoed: {echoed:?})"
    );
    for (code, message) in &busy {
        assert_eq!(code, "rate_limited", "busy envelope code, message: {message}");
        assert!(
            message.contains("at capacity"),
            "busy message must name the capacity, got: {message}"
        );
    }
    assert_eq!(echoed.len(), 2, "the admitted pair must both succeed");

    // Nothing was written twice upstream: the serial fixture saw exactly the
    // admitted calls, one at a time.
    let (total_calls, max_in_flight) = window_witness_totals(&witness_dir);
    assert_eq!(
        total_calls, 2,
        "the upstream must have seen exactly the admitted calls"
    );
    assert_eq!(max_in_flight, 1, "the fixture upstream is strictly serial");

    drop(gateway_child);
    Ok(())
}

#[tokio::test]
async fn execution_window_isolates_sibling_instances_and_scopes() -> TestResult {
    run_test_with_timeout(
        "execution_window_isolates_sibling_instances_and_scopes",
        execution_window_isolates_sibling_instances_and_scopes_inner(),
    )
    .await
}

async fn execution_window_isolates_sibling_instances_and_scopes_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let pythonpath = format!(
        "{}:{}",
        repo_root().join("satellite/python").display(),
        repo_root().join("satellite/cli/tests/fixtures").display()
    );
    let fixture = slow_fixture_script().display().to_string();
    let witness_dir = temp_dir.join("witness");
    std::fs::create_dir_all(&witness_dir)?;
    let witness = witness_dir.display().to_string();

    // One saturated slow instance, one fast sibling on the store scope, and
    // a fast agent-scope instance — three separate processes.
    let mcp_json = serde_json::json!({
        "mcpServers": {
            "win-slow": {
                "command": "python3",
                "args": [fixture],
                "env": {
                    "PYTHONPATH": pythonpath,
                    "TOOL_NAME": "slow_op",
                    "SLOW_MS": "1000",
                    "SCOPE_TAG": "win-slow",
                    "WITNESS_DIR": witness,
                },
                "_mcpstore": { "scopes": { "store": {} } },
            },
            "win-fast": {
                "command": "python3",
                "args": [fixture],
                "env": {
                    "PYTHONPATH": pythonpath,
                    "TOOL_NAME": "fast_op",
                    "SLOW_MS": "0",
                    "SCOPE_TAG": "win-fast",
                    "WITNESS_DIR": witness,
                },
                "_mcpstore": { "scopes": { "store": {} } },
            },
            "win-fast-agent": {
                "command": "python3",
                "args": [fixture],
                "env": {
                    "PYTHONPATH": pythonpath,
                    "TOOL_NAME": "agent_op",
                    "SLOW_MS": "0",
                    "SCOPE_TAG": "win-fast-agent",
                    "WITNESS_DIR": witness,
                },
                "_mcpstore": { "scopes": { "agents": { "agent-d": {} } } },
            },
        }
    });
    std::fs::write(&config_path, serde_json::to_string_pretty(&mcp_json)?)?;

    let store_args = vec!["--config-path".to_string(), config_path.display().to_string()];
    let daemon = TestDaemon::start_with_app_config(&store_args, WINDOW_APP_CONFIG).await?;
    daemon.connect_service("win-slow", "scope=store").await?;
    daemon.connect_service("win-fast", "scope=store").await?;
    daemon
        .connect_service("win-fast-agent", "scope=agent&agent_id=agent-d")
        .await?;
    // One proxy serves both faces: the store generic mount at /mcp plus the
    // dedicated agent-d mount at /mcp/agent-d (a running proxy hot-adds agent
    // scopes; a second proxy with a different generic scope is refused).
    let gateway = spawn_gateway(
        &daemon,
        &["--agent-mount".to_string(), "agent-d".to_string()],
    )
    .await?;
    let base = format!("http://127.0.0.1:{}", gateway.port);
    let client = connect_http_client(&format!("{base}/mcp")).await?;
    let agent_client = connect_http_client(&format!("{base}/mcp/agent-d")).await?;

    let mounted: Vec<String> = client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert!(
        mounted.contains(&"slow_op".to_string()) && mounted.contains(&"fast_op".to_string()),
        "the store mount must expose the two store instances' tools, got {mounted:?}"
    );
    let agent_mounted: Vec<String> = agent_client
        .list_all_tools()
        .await?
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(
        agent_mounted,
        vec!["agent_op".to_string()],
        "the agent-d mount must expose exactly its own instance's tool, got {agent_mounted:?}"
    );

    let window_args = |payload: String| {
        serde_json::json!({ "payload": payload })
            .as_object()
            .cloned()
            .unwrap()
    };

    // Saturate the slow instance while the fast sibling and the agent-scope
    // instance are called through their own mounts. Their results must come
    // back clean — no busy envelope from somebody else's full window.
    let (slow0, slow1, slow2, slow3, fast, agent) = tokio::join!(
        client.call_tool(
            CallToolRequestParams::new("slow_op").with_arguments(window_args("slow-0".to_string()))
        ),
        client.call_tool(
            CallToolRequestParams::new("slow_op").with_arguments(window_args("slow-1".to_string()))
        ),
        client.call_tool(
            CallToolRequestParams::new("slow_op").with_arguments(window_args("slow-2".to_string()))
        ),
        client.call_tool(
            CallToolRequestParams::new("slow_op").with_arguments(window_args("slow-3".to_string()))
        ),
        client.call_tool(
            CallToolRequestParams::new("fast_op").with_arguments(window_args("fast-now".to_string()))
        ),
        agent_client.call_tool(
            CallToolRequestParams::new("agent_op")
                .with_arguments(window_args("agent-now".to_string()))
        ),
    );
    let results = [
        slow0.expect("gateway always answers"),
        slow1.expect("gateway always answers"),
        slow2.expect("gateway always answers"),
        slow3.expect("gateway always answers"),
        fast.expect("gateway always answers"),
        agent.expect("gateway always answers"),
    ];

    let parse = |result: &rmcp::model::CallToolResult| {
        let value: serde_json::Value =
            serde_json::from_str(&window_result_text(result)).expect("fixture result json");
        value
    };

    let mut slow_ok = 0;
    let mut slow_pid = None;
    for result in results.iter().take(4) {
        if window_busy_envelope(result).is_none() {
            slow_ok += 1;
            let value = parse(result);
            assert_eq!(value["scope"], "win-slow");
            slow_pid = Some(value["pid"].as_u64().expect("fixture pid"));
        }
    }
    assert!(
        slow_ok >= 1,
        "the saturated instance must still serve within its window, got {slow_ok} ok"
    );
    let slow_pid = slow_pid.expect("at least one slow result carries the fixture pid");

    let fast = &results[4];
    assert!(
        window_busy_envelope(fast).is_none(),
        "the fast sibling must not inherit the slow instance's full window: {fast:?}"
    );
    let fast_value = parse(fast);
    assert_eq!(fast_value["scope"], "win-fast");
    let fast_pid = fast_value["pid"].as_u64().expect("fixture pid");

    let agent = &results[5];
    assert!(
        window_busy_envelope(agent).is_none(),
        "the agent-scope instance must not inherit the store instance's full window: {agent:?}"
    );
    let agent_value = parse(agent);
    assert_eq!(agent_value["scope"], "win-fast-agent");
    let agent_pid = agent_value["pid"].as_u64().expect("fixture pid");

    assert_ne!(
        fast_pid, agent_pid,
        "store and agent scope instances are distinct processes"
    );

    // Witness faces, attributed per fixture process: the slow fixture
    // dispatched exactly the calls that succeeded (nothing written twice)
    // strictly serially; the siblings each saw exactly their one call.
    let witnesses = window_witness_by_pid(&witness_dir);
    let slow_witness = witnesses
        .get(&slow_pid)
        .expect("the slow fixture process must have written its witness");
    assert_eq!(
        slow_witness["total_calls"].as_u64().unwrap_or(0) as usize,
        slow_ok,
        "the slow upstream must have seen exactly the successful calls"
    );
    assert_eq!(slow_witness["max_in_flight"].as_u64().unwrap_or(0), 1);
    assert_eq!(
        witnesses
            .get(&fast_pid)
            .expect("fast fixture witness")["total_calls"]
            .as_u64()
            .unwrap_or(0),
        1
    );
    assert_eq!(
        witnesses
            .get(&agent_pid)
            .expect("agent fixture witness")["total_calls"]
            .as_u64()
            .unwrap_or(0),
        1
    );

    drop(gateway);
    Ok(())
}

struct TestDaemon {
    socket: PathBuf,
    pid_path: PathBuf,
    home: PathBuf,
    child: tokio::process::Child,
    /// Where the daemon's HTTP API listens.
    core: std::net::SocketAddr,
}

impl TestDaemon {
    /// The base URL of the daemon's HTTP API.
    fn core_url(&self) -> String {
        format!("http://{}", self.core)
    }

    async fn start(
        store_args: &[String],
    ) -> Result<std::sync::Arc<Self>, Box<dyn std::error::Error>> {
        Self::start_with_env(store_args, &[]).await
    }

    /// Daemon with extra environment — the diagnostics probe needs the
    /// telemetry writer hold seam and fixture knobs.
    async fn start_with_env(
        store_args: &[String],
        extra_env: &[(&str, &str)],
    ) -> Result<std::sync::Arc<Self>, Box<dyn std::error::Error>> {
        Self::start_with_app_config_and_env(store_args, "", extra_env).await
    }

    /// Like `start`, but appends extra top-level TOML sections (for example
    /// `[tool_execution]`) to the app config the daemon reads at startup.
    async fn start_with_app_config(
        store_args: &[String],
        extra_app_config: &str,
    ) -> Result<std::sync::Arc<Self>, Box<dyn std::error::Error>> {
        Self::start_with_app_config_and_env(store_args, extra_app_config, &[]).await
    }

    /// One boot path carrying both injection faces: extra top-level TOML
    /// sections for the app config and extra environment for the daemon.
    async fn start_with_app_config_and_env(
        store_args: &[String],
        extra_app_config: &str,
        extra_env: &[(&str, &str)],
    ) -> Result<std::sync::Arc<Self>, Box<dyn std::error::Error>> {
        let config_path = store_args
            .windows(2)
            .find(|pair| pair[0] == "--config-path")
            .map(|pair| PathBuf::from(&pair[1]))
            .ok_or("test daemon requires --config-path")?;
        let dir = config_path.parent().ok_or("config path has no parent")?;
        let core = std::net::SocketAddr::from(([127, 0, 0, 1], reserve_local_port()));
        std::fs::write(
            dir.join("config.toml"),
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = {}\ncore_enabled = true\nweb_enabled = false\nrpc_port = 0\n{extra_app_config}",
                core.port()
            ),
        )?;
        // Keep the Unix socket below SUN_LEN even when macOS gives the test a
        // long per-user temp directory.
        let socket = PathBuf::from(format!(
            "/tmp/mcpstore-gw-{}-{}.sock",
            std::process::id(),
            core.port()
        ));
        let pid = dir.join("kernel.pid");
        let home = dir.join("home");
        std::fs::create_dir_all(&home)?;
        let mut child = tokio::process::Command::new(cli_bin())
            .arg("start")
            .args(store_args)
            .current_dir(repo_root())
            .env("MCPSTORE_SOCKET", &socket)
            .env("MCPSTORE_PID", &pid)
            .env("HOME", &home)
            .envs(extra_env.iter().map(|(key, value)| (*key, *value)))
            .env_remove("DYLD_FALLBACK_LIBRARY_PATH")
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .spawn()?;
        let core_url = format!("http://{core}");
        let client = reqwest::Client::new();
        // Deadline, not iteration count: a fully parallel suite boots ~10
        // daemons + fixtures at once and daemon startup (plugin bootstrap,
        // KV, core bind) legitimately exceeds 5s under that load.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while tokio::time::Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                return Err(format!("test daemon exited with {status}").into());
            }
            if client
                .get(format!("{core_url}/health"))
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
            {
                return Ok(std::sync::Arc::new(Self {
                    child,
                    core,
                    socket,
                    pid_path: pid,
                    home,
                }));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err("test daemon did not become ready".into())
    }

    fn pid(&self) -> u32 {
        self.child.id().expect("daemon pid")
    }

    /// CLI against this daemon over the kernel socket (daemon mode).
    fn daemon_cli(&self, args: &[String]) -> Output {
        Command::new(cli_bin())
            .args(args)
            .current_dir(repo_root())
            .env("MCPSTORE_SOCKET", &self.socket)
            .env("MCPSTORE_PID", &self.pid_path)
            .env("HOME", &self.home)
            .output()
            .expect("failed to run mcpstore cli against the daemon")
    }

    async fn connect_service(&self, service_name: &str, scope_query: &str) -> TestResult {
        let client = reqwest::Client::new();
        let base = format!("{}/services/{service_name}", self.core_url());
        let response = client
            .post(format!("{base}/connect?{scope_query}"))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(format!("service connect failed: {}", response.text().await?).into());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while tokio::time::Instant::now() < deadline {
            let state: serde_json::Value = client
                .get(format!("{base}/state?{scope_query}"))
                .send()
                .await?
                .json()
                .await?;
            match state["data"]["phase"].as_str() {
                Some("running") => break,
                Some("failed") => return Err(format!("service failed to connect: {state}").into()),
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        // /connect is fire-and-forget: phase flips to running at
        // TransportConnected, but the instance lands in the registry only
        // after tool sync. Gateway mounts enumerate the scoped registry
        // catalog, so wait for that same view to become non-empty — polling
        // phase alone loses the race under parallel load (mount sees 0 tools).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while tokio::time::Instant::now() < deadline {
            let catalog: serde_json::Value = client
                .get(format!("{}/tools/list?{scope_query}", self.core_url()))
                .send()
                .await?
                .json()
                .await?;
            let registered = catalog["data"]["tools"].as_array().is_some_and(|tools| {
                tools
                    .iter()
                    .any(|tool| tool["service_name"].as_str() == Some(service_name))
            });
            if registered {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(format!("service {service_name} registered but its scope catalog stayed empty").into())
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        // A gateway is this daemon's child and outlives a daemon that is
        // killed. A test that failed after it started one would leave that
        // gateway running, so the gateways go while the daemon still answers;
        // `kill_on_drop` then follows for the daemon itself.
        stop_gateways(self.core);
    }
}

/// `POST /gateway/stop` from a `Drop`, which cannot await: one blocking
/// request with short timeouts, given up on a daemon that no longer answers.
fn stop_gateways(core: std::net::SocketAddr) {
    use std::io::{Read, Write};
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&core, Duration::from_secs(2)) else {
        return;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let request = b"POST /gateway/stop HTTP/1.0\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n";
    if stream.write_all(request).is_err() {
        return;
    }
    // The daemon answers once its gateway is gone; HTTP/1.0 closes after it.
    let mut sink = [0u8; 1024];
    while stream.read(&mut sink).is_ok_and(|read| read > 0) {}
}

struct GatewayChild {
    daemon: std::sync::Arc<TestDaemon>,
    port: u16,
}

async fn spawn_gateway(
    daemon: &std::sync::Arc<TestDaemon>,
    args: &[String],
) -> Result<GatewayChild, Box<dyn std::error::Error>> {
    spawn_gateway_on(daemon, reserve_local_port(), args).await
}

/// Start the daemon's gateway proxy on a chosen port: a URL a published
/// directory was bound to is re-served by starting on that port again.
async fn spawn_gateway_on(
    daemon: &std::sync::Arc<TestDaemon>,
    port: u16,
    args: &[String],
) -> Result<GatewayChild, Box<dyn std::error::Error>> {
    let mut url = reqwest::Url::parse(&format!("{}/gateway/start", daemon.core_url()))?;
    let mut query = vec![("port", port.to_string())];
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let value = if flag.starts_with("--expose-") {
            index += 1;
            None
        } else {
            index += 1;
            let value = args.get(index).ok_or("missing gateway test argument")?;
            index += 1;
            Some(value.as_str())
        };
        let key = match flag {
            "--scope" => "scope",
            "--agent" => "agent_id",
            "--agent-mount" => "agent_scopes",
            "--instance-id" => "instance_id",
            "--session-key" => "session_key",
            "--expose-session-state-tools" => "expose_session_state",
            "--expose-tool-override-tools" => "expose_tool",
            "--expose-prompt-override-tools" => "expose_prompt",
            "--expose-resource-override-tools" => "expose_resource",
            "--expose-openapi-tools" => "expose_openapi",
            "--expose-service-tools" => "expose_service",
            "--expose-kv-tools" => "expose_kv",
            "--expose-search-tools" => "expose_search",
            other => return Err(format!("unsupported gateway test argument: {other}").into()),
        };
        query.push((key, value.unwrap_or("true").to_string()));
    }
    url.query_pairs_mut().extend_pairs(query);
    let client = reqwest::Client::new();
    let response = client.post(url).send().await?;
    if !response.status().is_success() {
        return Err(format!("gateway start failed: {}", response.text().await?).into());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        let status: serde_json::Value = client
            .get(format!("{}/gateway/status?port={port}", daemon.core_url()))
            .send()
            .await?
            .json()
            .await?;
        if status["data"]["running"] == true {
            return Ok(GatewayChild {
                daemon: std::sync::Arc::clone(daemon),
                port,
            });
        }
        if status["data"]["boot"]["phase"] == "failed" {
            return Err(format!("gateway boot failed: {status}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("gateway proxy did not become ready".into())
}

impl GatewayChild {
    async fn shutdown(self) -> String {
        match reqwest::Client::new()
            .post(format!("{}/gateway/stop", self.daemon.core_url()))
            .send()
            .await
        {
            Ok(response) => response.text().await.unwrap_or_default(),
            Err(error) => error.to_string(),
        }
    }
}

async fn connect_http_client(
    base_url: &str,
) -> Result<rmcp::service::RunningService<rmcp::RoleClient, ()>, Box<dyn std::error::Error>> {
    let mut last_error = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(base_url.to_string()),
        );
        match ().serve_with_lifecycle(transport, discover_lifecycle()).await {
            Ok(client) => return Ok(client),
            Err(error) => {
                last_error = error.to_string();
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }

    Err(format!("streamable-http MCP handshake timed out: {last_error}").into())
}

// ---- FS catalog: the surface `mcpstore fs` publishes a directory from ----

/// Unpadded base64url, as a published directory writes the binding header.
fn base64url(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let bytes = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let packed = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        out.push(ALPHABET[(packed >> 18 & 63) as usize] as char);
        out.push(ALPHABET[(packed >> 12 & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(packed >> 6 & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(packed & 63) as usize] as char);
        }
    }
    out
}

/// The `mcpstore-fs-binding` header a directory of this scope sends.
fn fs_binding_header(scope: &ScopeRef, client_id: Option<&str>) -> String {
    let document = serde_json::json!({ "scope": scope, "client_id": client_id });
    base64url(&serde_json::to_vec(&document).expect("binding serializes"))
}

/// One POST to a mount, carrying a binding assertion when given.
async fn post_mount(
    url: &str,
    binding: Option<&str>,
    body: Option<serde_json::Value>,
) -> Result<(reqwest::StatusCode, serde_json::Value), Box<dyn std::error::Error>> {
    let mut request = reqwest::Client::new()
        .post(url)
        .header("Accept", "application/json, text/event-stream");
    if let Some(binding) = binding {
        request = request.header("mcpstore-fs-binding", binding);
    }
    if let Some(body) = &body {
        request = request.json(body);
    }
    let response = request.send().await?;
    let status = response.status();
    let event_stream = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    let text = response.text().await?;
    let json = if event_stream {
        let data = text
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .ok_or("event stream carried no data line")?;
        serde_json::from_str(data.trim())?
    } else {
        serde_json::from_str(&text)?
    };
    Ok((status, json))
}

async fn fs_catalog(
    mount_url: &str,
    binding: Option<&str>,
) -> Result<(reqwest::StatusCode, serde_json::Value), Box<dyn std::error::Error>> {
    post_mount(&format!("{mount_url}/fs-catalog"), binding, None).await
}

fn greet_call(name: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "greet", "arguments": { "name": name } },
    })
}

/// Text of the single text block a `greet` call returned.
fn greeted(response: &serde_json::Value) -> &str {
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no greeting in {response}"))
}

/// Catalog items of one kind, keyed by their public key.
fn items_of<'a>(
    catalog: &'a serde_json::Value,
    kind: &str,
) -> std::collections::BTreeMap<String, &'a serde_json::Value> {
    catalog["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter(|item| item["kind"] == kind)
        .map(|item| (item["key"].as_str().expect("key").to_string(), item))
        .collect()
}

/// An MCP list the mount served, keyed by its public key.
fn served_by(
    list: &[serde_json::Value],
    key_field: &str,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    list.iter()
        .map(|entry| {
            (
                entry[key_field].as_str().expect("key").to_string(),
                entry.clone(),
            )
        })
        .collect()
}

#[tokio::test]
async fn gateway_fs_catalog_matches_the_mount_and_pins_its_binding() -> TestResult {
    run_test_with_timeout(
        "gateway_fs_catalog_matches_the_mount_and_pins_its_binding",
        gateway_fs_catalog_matches_the_mount_and_pins_its_binding_inner(),
    )
    .await
}

/// The FS catalog of a wired client mount states exactly what the mount's own
/// lists serve — public keys, public ownership, original keys — and nothing
/// private. Reading it publishes nothing. A request asserting that surface is
/// served; one asserting another scope is refused before any tool runs.
async fn gateway_fs_catalog_matches_the_mount_and_pins_its_binding_inner() -> TestResult {
    use reqwest::StatusCode;
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    // Two services of agent:claude share `greet`, the README and `explain`:
    // the tool keeps one public name with two owners; the others get two keys.
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "demo",
            "claude",
            &[
                ("MCPSTORE_FIXTURE_TEMPLATE", "1".to_string()),
                ("MCPSTORE_FIXTURE_EXTRA_PROMPTS", "9".to_string()),
                ("MCPSTORE_PRIVATE_TOKEN", "FS_ENV_SECRET".to_string()),
            ],
        )),
        "add agent demo",
    );
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "mirror",
            "claude",
            &[("MCPSTORE_FIXTURE_LABEL", "mirror".to_string())],
        )),
        "add agent mirror",
    );
    // The wired ledger decides the mount's exposure: search is on here.
    std::fs::write(
        temp_dir.join("gateway-wired.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "entries": [{
                "client_id": "claude",
                "applied_at_unix_ms": 0,
                "expose": {
                    "session_state": false,
                    "tool": false,
                    "prompt": false,
                    "resource": false,
                    "openapi": false,
                    "service": false,
                    "kv": false,
                    "search": true,
                },
            }]
        }))?,
    )?;

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon
        .connect_service("demo", "scope=agent&agent_id=claude")
        .await?;
    daemon
        .connect_service("mirror", "scope=agent&agent_id=claude")
        .await?;
    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let mount_url = format!("http://127.0.0.1:{}/mcp/claude", gateway_child.port);
    let client = match connect_http_client(&mount_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "client mount handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };
    let tools = wait_for_mount_tools(&client, &["greet".to_string()], 15).await?;
    assert_eq!(tools, vec!["greet".to_string()]);

    let claude = ScopeRef::Agent {
        agent_id: "claude".to_string(),
    };
    let binding = fs_binding_header(&claude, Some("claude"));

    // Read first. Ten prompts exist, yet no search helper is in the catalog
    // until the mount's own list serves them: reading publishes nothing.
    let (status, catalog) = fs_catalog(&mount_url, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        catalog["binding"],
        serde_json::json!({ "scope": claude, "client_id": "claude" })
    );
    assert_eq!(catalog["services"], serde_json::json!(["demo", "mirror"]));
    assert_eq!(
        items_of(&catalog, "tool")["greet"]["display_services"],
        serde_json::json!(["demo", "mirror"])
    );

    let resources = items_of(&catalog, "resource");
    assert_eq!(resources.len(), 2);
    let owners = resources
        .values()
        .map(|item| item["display_services"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        owners,
        vec![serde_json::json!(["demo"]), serde_json::json!(["mirror"])]
    );
    for (key, item) in &resources {
        assert!(
            key.starts_with("mcpstore://gateway/") && key.ends_with("fixture:%2F%2Fdocs%2Freadme"),
            "{key}"
        );
        assert_eq!(item["layout_key"], "fixture://docs/readme");
    }

    let templates = items_of(&catalog, "resource_template");
    assert_eq!(templates.len(), 1, "only demo declares a template");
    let (key, template) = templates.first_key_value().expect("template");
    assert!(
        key.contains("/template/") && key.ends_with("fixture:%2F%2Fdocs%2F%7Bname%7D"),
        "{key}"
    );
    assert_eq!(template["layout_key"], "fixture://docs/{name}");
    assert_eq!(template["display_services"], serde_json::json!(["demo"]));

    let prompts = items_of(&catalog, "prompt");
    assert_eq!(prompts.len(), 11);
    let duplicated: Vec<&serde_json::Value> = prompts
        .values()
        .filter(|item| item["layout_key"] == "explain")
        .copied()
        .collect();
    assert_eq!(duplicated.len(), 2);
    for item in duplicated {
        assert!(item["key"].as_str().unwrap().ends_with("__explain"));
    }
    for (key, item) in &prompts {
        if item["layout_key"] != "explain" {
            assert_eq!(item["key"], *key);
            assert_eq!(item["display_services"], serde_json::json!(["demo"]));
        }
    }

    // Every descriptor is what the mount's own list serves.
    let served = [
        (
            serde_json::to_value(client.list_all_tools().await?)?,
            "name",
            "tool",
        ),
        (
            serde_json::to_value(client.list_all_resources().await?)?,
            "uri",
            "resource",
        ),
        (
            serde_json::to_value(client.list_all_resource_templates().await?)?,
            "uriTemplate",
            "resource_template",
        ),
        (
            serde_json::to_value(client.list_all_prompts().await?)?,
            "name",
            "prompt",
        ),
    ];
    for (list, key_field, kind) in served {
        let descriptors: std::collections::BTreeMap<String, serde_json::Value> =
            items_of(&catalog, kind)
                .into_iter()
                .map(|(key, item)| (key, item["descriptor"].clone()))
                .collect();
        assert_eq!(
            descriptors,
            served_by(list.as_array().expect("list"), key_field),
            "{kind}"
        );
    }
    let fixture = fixture_script().to_string_lossy().into_owned();
    for secret in [
        "FS_ENV_SECRET",
        "MCPSTORE_PRIVATE_TOKEN",
        "Authorization",
        "PYTHONPATH",
        fixture.as_str(),
    ] {
        assert!(
            !catalog.to_string().contains(secret),
            "fs catalog leaked sensitive configuration marker: {secret}"
        );
    }

    // Listing the ten prompts through the mount activated search_prompt: only
    // now is the helper part of the catalog, under a new digest.
    let (status, activated) = fs_catalog(&mount_url, Some(&binding)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        activated["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter(|item| item["kind"] == "tool")
            .map(|item| item["key"].as_str().expect("key"))
            .collect::<Vec<_>>(),
        vec!["greet", "search_prompt"]
    );
    assert_eq!(
        items_of(&activated, "tool")["search_prompt"]["display_services"],
        serde_json::json!([])
    );
    assert_ne!(activated["digest"], catalog["digest"]);
    let (_, again) = fs_catalog(&mount_url, None).await?;
    assert_eq!(again, activated);

    // A directory of the whole store is another surface: refused on reads
    // and on calls, naming the mount that actually serves.
    let store_binding = fs_binding_header(&ScopeRef::Store, None);
    let serving = serde_json::json!({ "scope": claude, "client_id": "claude" });
    for (status, refused) in [
        fs_catalog(&mount_url, Some(&store_binding)).await?,
        post_mount(
            &mount_url,
            Some(&store_binding),
            Some(greet_call("Refused")),
        )
        .await?,
    ] {
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(refused["error"]["code"], "fs_binding_mismatch");
        assert_eq!(refused["error"]["mount"], serving);
    }
    let (status, refused) =
        post_mount(&mount_url, Some("%%%"), Some(greet_call("Refused"))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["error"]["code"], "fs_binding_invalid");

    // The directory's own calls run, asserted or not.
    for binding in [Some(binding.as_str()), None] {
        let (status, served) = post_mount(&mount_url, binding, Some(greet_call("Bound"))).await?;
        assert_eq!(status, StatusCode::OK, "{served}");
        let text = greeted(&served);
        assert!(
            text == "Hello, Bound!" || text == "mirror: Hello, Bound!",
            "{text}"
        );
    }

    // The descriptor sits behind the mount's own guards: POST-only, and only
    // on a mount that exists.
    let response = reqwest::Client::new()
        .get(format!("{mount_url}/fs-catalog"))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response
            .headers()
            .get("allow")
            .and_then(|value| value.to_str().ok()),
        Some("POST")
    );
    let response = reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{}/mcp/inactive/fs-catalog",
            gateway_child.port
        ))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_reads_concrete_uris_of_listed_templates() -> TestResult {
    run_test_with_timeout(
        "gateway_reads_concrete_uris_of_listed_templates",
        gateway_reads_concrete_uris_of_listed_templates_inner(),
    )
    .await
}

/// A directory materializes concrete URIs of a listed resource template. The
/// mount reads them through the instance that lists the template, with the URI
/// that instance declared; a URI no listing and no template claims is refused,
/// and a disabled template leaves the catalog and stops serving.
async fn gateway_reads_concrete_uris_of_listed_templates_inner() -> TestResult {
    use reqwest::StatusCode;
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_args(
            &config_path,
            "demo",
            &[("MCPSTORE_FIXTURE_TEMPLATE", "1".to_string())],
        )),
        "add demo",
    );
    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("demo", "scope=store").await?;
    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let mount_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let binding = fs_binding_header(&ScopeRef::Store, None);
    let (status, catalog) = fs_catalog(&mount_url, Some(&binding)).await?;
    assert_eq!(status, StatusCode::OK);
    let templates = items_of(&catalog, "resource_template");
    let resources = items_of(&catalog, "resource");
    let template = templates
        .first_key_value()
        .expect("demo lists a template")
        .0;
    let readme = resources
        .first_key_value()
        .expect("demo lists a resource")
        .0;
    let read = |uri: &str| {
        serde_json::json!({
            "jsonrpc": "2.0", "id": 7, "method": "resources/read", "params": { "uri": uri }
        })
    };

    let guide = template.replace("%7Bname%7D", "guide");
    let (status, served) = post_mount(&mount_url, Some(&binding), Some(read(&guide))).await?;
    assert_eq!(status, StatusCode::OK, "{served}");
    assert_eq!(
        served["result"]["contents"][0]["uri"],
        "fixture://docs/guide"
    );
    assert_eq!(
        served["result"]["contents"][0]["text"],
        "Fixture document: guide"
    );

    // Neither listed nor an instance of the template.
    let elsewhere = readme.replace("docs%2Freadme", "elsewhere%2Freadme");
    let (_, refused) = post_mount(&mount_url, Some(&binding), Some(read(&elsewhere))).await?;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert!(refused["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Unknown gateway resource URI"));

    // A disabled template is no longer part of the surface.
    let mut route = reqwest::Url::parse(&format!(
        "{}/services/demo/resource_template_routes",
        daemon.core_url()
    ))?;
    route.query_pairs_mut().extend_pairs([
        ("scope", "store"),
        ("uri_template", "fixture://docs/{name}"),
    ]);
    let response = reqwest::Client::new()
        .put(route)
        .json(&serde_json::json!({ "enabled": false }))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.text().await?);
    let (status, catalog) = fs_catalog(&mount_url, Some(&binding)).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        items_of(&catalog, "resource_template").is_empty(),
        "{catalog}"
    );
    let (_, refused) = post_mount(&mount_url, Some(&binding), Some(read(&guide))).await?;
    assert!(refused.get("result").is_none(), "{refused}");

    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_fs_catalog_degrades_around_a_dead_scope_member_and_narrowed_mounts() -> TestResult {
    run_test_with_timeout(
        "gateway_fs_catalog_degrades_around_a_dead_scope_member_and_narrowed_mounts",
        gateway_fs_catalog_degrades_around_a_dead_scope_member_and_narrowed_mounts_inner(),
    )
    .await
}

/// A scope with an instance that cannot be listed still serves a catalog: the
/// dead member is named in `degraded`, absent from `services` and its entries
/// are gone. A mount narrowed to one instance describes nothing, and runs
/// nothing of a scope's directory either.
async fn gateway_fs_catalog_degrades_around_a_dead_scope_member_and_narrowed_mounts_inner()
-> TestResult {
    use reqwest::StatusCode;
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_args(&config_path, "demo", &[])),
        "add demo",
    );
    // Registered but never connectable: every scope page skips it.
    let dead_args = vec![
        "add".to_string(),
        "dead".to_string(),
        "--config-path".to_string(),
        config_path.display().to_string(),
        "--transport".to_string(),
        "stdio".to_string(),
        "--".to_string(),
        "definitely-not-a-real-binary-xyz".to_string(),
    ];
    assert_success(&run_cli(&dead_args), "add dead");

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("demo", "scope=store").await?;

    let scope_child = spawn_gateway(&daemon, &[]).await?;
    let (status, catalog) =
        fs_catalog(&format!("http://127.0.0.1:{}/mcp", scope_child.port), None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(catalog["degraded"], serde_json::json!(["dead"]));
    let services = catalog["services"]
        .as_array()
        .expect("services array");
    assert!(
        !services.iter().any(|service| service == "dead"),
        "a degraded service keeps no directory: {catalog}"
    );
    assert!(
        !catalog.to_string().contains("definitely-not-a-real-binary"),
        "no entry of a degraded service may appear: {catalog}"
    );
    let _ = scope_child.shutdown().await;

    let instance_id = ServiceInstanceKey::new("demo", ScopeRef::Store).instance_id();
    let instance_child = spawn_gateway(
        &daemon,
        &["--instance-id".to_string(), instance_id.to_string()],
    )
    .await?;
    let instance_url = format!("http://127.0.0.1:{}/mcp", instance_child.port);
    let (status, refused) = fs_catalog(&instance_url, None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(refused["error"]["code"], "fs_catalog_narrowed");

    // A whole-store directory must not run against the narrowed view.
    let store_binding = fs_binding_header(&ScopeRef::Store, None);
    for (status, refused) in [
        fs_catalog(&instance_url, Some(&store_binding)).await?,
        post_mount(&instance_url, Some(&store_binding), Some(greet_call("Old"))).await?,
    ] {
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(refused["error"]["code"], "fs_binding_mismatch");
        assert_eq!(refused["error"]["mount"], serde_json::Value::Null);
    }
    let _ = instance_child.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn gateway_fs_binding_does_not_survive_a_recycled_mount_url() -> TestResult {
    run_test_with_timeout(
        "gateway_fs_binding_does_not_survive_a_recycled_mount_url",
        gateway_fs_binding_does_not_survive_a_recycled_mount_url_inner(),
    )
    .await
}

/// A gateway URL reused for another scope is a different surface: the old
/// directory's reads and calls are refused there, never run against the new
/// scope, while the new scope's own traffic is served.
async fn gateway_fs_binding_does_not_survive_a_recycled_mount_url_inner() -> TestResult {
    use reqwest::StatusCode;
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    for (args, step) in [
        (
            fixture_add_args(
                &config_path,
                "demo",
                &[("MCPSTORE_FIXTURE_LABEL", "store".to_string())],
            ),
            "add store demo",
        ),
        (
            fixture_add_agent_args(
                &config_path,
                "demo",
                "research",
                &[("MCPSTORE_FIXTURE_LABEL", "research".to_string())],
            ),
            "add research demo",
        ),
    ] {
        assert_success(&run_cli(&args), step);
    }

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;
    daemon.connect_service("demo", "scope=store").await?;
    daemon
        .connect_service("demo", "scope=agent&agent_id=research")
        .await?;

    let port = reserve_local_port();
    let mount_url = format!("http://127.0.0.1:{port}/mcp");
    let store_child = spawn_gateway_on(&daemon, port, &[]).await?;
    let (status, catalog) = fs_catalog(&mount_url, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        catalog["binding"],
        serde_json::json!({ "scope": ScopeRef::Store, "client_id": null })
    );
    let store_binding = fs_binding_header(&ScopeRef::Store, None);
    let (status, served) =
        post_mount(&mount_url, Some(&store_binding), Some(greet_call("Store"))).await?;
    assert_eq!(status, StatusCode::OK, "{served}");
    assert_eq!(greeted(&served), "store: Hello, Store!");
    let _ = store_child.shutdown().await;

    // Same URL, re-served as the generic mount of agent:research.
    let research_child = spawn_gateway_on(
        &daemon,
        port,
        &[
            "--scope".to_string(),
            "agent".to_string(),
            "--agent".to_string(),
            "research".to_string(),
        ],
    )
    .await?;
    let research = ScopeRef::Agent {
        agent_id: "research".to_string(),
    };
    let research_binding = fs_binding_header(&research, None);
    let serving = serde_json::json!({ "scope": research, "client_id": null });
    for (status, refused) in [
        fs_catalog(&mount_url, Some(&store_binding)).await?,
        post_mount(&mount_url, Some(&store_binding), Some(greet_call("Old"))).await?,
    ] {
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(refused["error"]["code"], "fs_binding_mismatch");
        assert_eq!(refused["error"]["mount"], serving);
    }
    let (status, catalog) = fs_catalog(&mount_url, Some(&research_binding)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(catalog["binding"], serving);
    let (status, served) =
        post_mount(&mount_url, Some(&research_binding), Some(greet_call("New"))).await?;
    assert_eq!(status, StatusCode::OK, "{served}");
    assert_eq!(greeted(&served), "research: Hello, New!");
    let (status, served) = post_mount(&mount_url, None, Some(greet_call("New"))).await?;
    assert_eq!(status, StatusCode::OK, "{served}");
    assert_eq!(greeted(&served), "research: Hello, New!");
    let _ = research_child.shutdown().await;
    Ok(())
}

// ---- `mcpstore fs`: a mount published as a directory ----

/// Run `mcpstore fs` as the user of `home`, whose private data directory
/// holds the binding registry.
fn run_fs(home: &Path, args: &[String], env: &[(&str, String)]) -> Output {
    let mut command = Command::new(cli_bin());
    command
        .arg("fs")
        .args(args)
        .current_dir(repo_root())
        .env("HOME", home);
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("failed to run mcpstore fs")
}

/// Arguments publishing `mount` to `out`, with one instance of the fixture's
/// resource template.
fn fs_publish_args(
    mount: &str,
    scope: &str,
    agent: Option<&str>,
    out: &Path,
    token_env: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "publish".to_string(),
        "--scope".to_string(),
        scope.to_string(),
        "--mount".to_string(),
        mount.to_string(),
        "--out".to_string(),
        out.display().to_string(),
        "--resource".to_string(),
        "fixture://docs/guide".to_string(),
    ];
    if let Some(agent) = agent {
        args.extend(["--agent".to_string(), agent.to_string()]);
    }
    if let Some(token_env) = token_env {
        args.extend(["--token-env".to_string(), token_env.to_string()]);
    }
    args
}

/// Every regular file below `dir`, `/`-separated paths relative to it.
fn files_under(dir: &Path) -> Vec<String> {
    fn walk(prefix: &str, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("a published directory") {
            let entry = entry.expect("a published entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = format!("{prefix}{name}");
            if entry.file_type().expect("an entry type").is_dir() {
                walk(&format!("{path}/"), &entry.path(), out);
            } else {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk("", dir, &mut out);
    out.sort();
    out
}

/// The text of one file of a published directory.
fn published_text(root: &Path, relative: &str) -> String {
    std::fs::read_to_string(root.join(relative))
        .unwrap_or_else(|cause| panic!("{}: {cause}", root.join(relative).display()))
}

#[tokio::test]
async fn fs_directory_follows_its_mount() -> TestResult {
    run_test_with_timeout(
        "fs_directory_follows_its_mount",
        fs_directory_follows_its_mount_inner(),
    )
    .await
}

/// A published directory is what its mount serves, registered without a
/// credential; `fs refresh` replaces only the exact generation it published,
/// and only from the mount it was bound to. `search` reads the directory.
async fn fs_directory_follows_its_mount_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let template = ("MCPSTORE_FIXTURE_TEMPLATE", "1".to_string());
    for (args, step) in [
        (
            fixture_add_args(
                &config_path,
                "demo",
                &[
                    template.clone(),
                    ("MCPSTORE_FIXTURE_LABEL", "store".to_string()),
                ],
            ),
            "add store demo",
        ),
        (
            fixture_add_agent_args(
                &config_path,
                "demo",
                "research",
                &[
                    template.clone(),
                    ("MCPSTORE_FIXTURE_LABEL", "research".to_string()),
                ],
            ),
            "add research demo",
        ),
    ] {
        assert_success(&run_cli(&args), step);
    }
    let daemon = TestDaemon::start(&[
        "--config-path".to_string(),
        config_path.display().to_string(),
    ])
    .await?;
    daemon.connect_service("demo", "scope=store").await?;
    daemon
        .connect_service("demo", "scope=agent&agent_id=research")
        .await?;
    let port = reserve_local_port();
    let mount = format!("http://127.0.0.1:{port}/mcp");
    let gateway_child = spawn_gateway_on(&daemon, port, &[]).await?;
    // The daemon's user publishes: the registry is in their data directory.
    let home = temp_dir.join("home");
    let registry_file = home.join(".mcpstore/fs/bindings.json");
    let root = temp_dir.join("scope-fs");
    let text_of = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let refused = |output: &Output, step: &str, expected: &str| {
        assert!(
            !output.status.success() && text_of(&output.stderr).contains(expected),
            "{step}: status={}\nstdout=\n{}\nstderr=\n{}",
            output.status,
            text_of(&output.stdout),
            text_of(&output.stderr)
        );
    };
    let manifest = |root: &Path| -> serde_json::Value {
        serde_json::from_str(&published_text(root, ".mcpstore/fs.json"))
            .expect("a directory manifest")
    };

    let published = run_fs(
        &home,
        &fs_publish_args(&mount, "store", None, &root, None),
        &[],
    );
    assert_success(&published, "publish the store scope");
    assert!(
        text_of(&published.stdout).contains(&format!(
            "Published {} (generation 1): 1 tools, 2 resources, 0 skill files, 1 prompts, 1 \
             resource templates in 9 files, ",
            root.canonicalize()?.display()
        )),
        "{}",
        text_of(&published.stdout)
    );
    let tree = [
        ".mcpstore/fs.json",
        "demo/prompts/explain.json",
        "demo/resources/fixture/docs/guide",
        "demo/resources/fixture/docs/readme",
        "demo/tools/greet",
        "prompts/explain.json",
        "resources/fixture/docs/guide",
        "resources/fixture/docs/readme",
        "search",
        "tools/greet",
    ];
    assert_eq!(files_under(&root), tree);
    for path in [
        "resources/fixture/docs/readme",
        "demo/resources/fixture/docs/readme",
    ] {
        assert_eq!(
            published_text(&root, path),
            "store: This is the MCPStore fixture resource.",
            "{path}"
        );
    }
    for path in [
        "resources/fixture/docs/guide",
        "demo/resources/fixture/docs/guide",
    ] {
        assert_eq!(
            published_text(&root, path),
            "store: Fixture document: guide",
            "{path}"
        );
    }
    let script = published_text(&root, "tools/greet");
    assert_eq!(published_text(&root, "demo/tools/greet"), script);
    assert!(
        script.contains("Greet caller.") && script.ends_with("exec \"$driver\" \"${args[@]}\"\n"),
        "{script}"
    );
    let prompt: serde_json::Value =
        serde_json::from_str(&published_text(&root, "prompts/explain.json"))?;
    assert_eq!(prompt["name"], "explain");
    assert_eq!(prompt["arguments"][0]["name"], "topic");
    let store = serde_json::json!({ "scope": ScopeRef::Store, "client_id": null });
    assert_eq!(manifest(&root)["format"], 1);
    assert_eq!(manifest(&root)["generation"], 1);
    assert_eq!(manifest(&root)["binding"], store);
    assert_eq!(manifest(&root)["services"], serde_json::json!(["demo"]));
    assert_eq!(manifest(&root)["paths"]["tools/greet"]["executable"], true);
    assert_eq!(
        manifest(&root)["paths"]["resources/fixture/docs/readme"]["executable"],
        false
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |relative: &str| {
            std::fs::metadata(root.join(relative))
                .expect("a published entry")
                .permissions()
                .mode()
                & 0o777
        };
        for (relative, expected) in [
            ("", 0o700),
            (".mcpstore", 0o700),
            ("tools", 0o700),
            ("tools/greet", 0o700),
            ("search", 0o700),
            ("resources/fixture/docs/readme", 0o600),
            ("prompts/explain.json", 0o600),
            (".mcpstore/fs.json", 0o600),
        ] {
            assert_eq!(mode(relative), expected, "{relative}");
        }
    }
    let registry = || -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(&registry_file).expect("a binding registry"))
            .expect("registry JSON")
    };
    let registered = |root: &Path| -> serde_json::Value {
        let root = serde_json::json!(root.canonicalize().expect("a published root"));
        registry()["bindings"]
            .as_array()
            .expect("bindings")
            .iter()
            .find(|binding| binding["root"] == root)
            .cloned()
            .expect("a registered root")
    };
    let registration = registered(&root);
    assert_eq!(registration["origin"], format!("http://127.0.0.1:{port}"));
    assert_eq!(registration["mount"], "/mcp");
    assert_eq!(registration["binding"], store);
    assert_eq!(registration["generation"], 1);
    assert_eq!(registration["pending"], serde_json::Value::Null);
    assert_eq!(registration["token_env"], serde_json::Value::Null);
    assert_eq!(
        registration["resources"],
        serde_json::json!(["fixture://docs/guide"])
    );

    refused(
        &run_fs(
            &home,
            &fs_publish_args(&mount, "store", None, &root, None),
            &[],
        ),
        "publish over an existing directory",
        "exists. Publish takes over a directory that does not exist yet",
    );
    refused(
        &run_fs(
            &home,
            &fs_publish_args(
                &mount,
                "agent",
                Some("research"),
                &temp_dir.join("elsewhere"),
                None,
            ),
            &[],
        ),
        "publish the store mount as agent:research",
        "serves the store scope, not the agent:research scope named by --scope and --agent",
    );
    assert!(!temp_dir.join("elsewhere").exists());
    assert_eq!(registry()["bindings"].as_array().unwrap().len(), 1);

    let refresh = |root: &Path, env: &[(&str, String)]| {
        run_fs(
            &home,
            &[
                "refresh".to_string(),
                "--root".to_string(),
                root.display().to_string(),
            ],
            env,
        )
    };
    // A file the user put in is neither replaced nor removed, and it keeps
    // the generation from being replaced.
    std::fs::write(root.join("notes.txt"), "keep me")?;
    refused(
        &refresh(&root, &[]),
        "refresh over a user's file",
        "holds generation 1, but notes.txt is not in the manifest. Refresh replaces only the \
         exact generation it published",
    );
    assert_eq!(published_text(&root, "notes.txt"), "keep me");
    assert_eq!(manifest(&root)["generation"], 1);
    std::fs::remove_file(root.join("notes.txt"))?;
    let refreshed = refresh(&root, &[]);
    assert_success(&refreshed, "refresh");
    assert!(
        text_of(&refreshed.stdout).contains(&format!(
            "Refreshed {} (generation 2): 1 tools, 2 resources, ",
            root.canonicalize()?.display()
        )),
        "{}",
        text_of(&refreshed.stdout)
    );
    assert_eq!(files_under(&root), tree);
    assert_eq!(manifest(&root)["generation"], 2);
    assert_eq!(registered(&root)["generation"], 2);
    assert!(
        !std::fs::read_dir(&temp_dir)?.any(|entry| {
            entry
                .expect("a temp entry")
                .file_name()
                .to_string_lossy()
                .starts_with(".scope-fs.")
        }),
        "a staging or backup directory was left beside the root"
    );

    // The same URL served for another scope is another surface: the store's
    // directory is not refreshed from it.
    let _ = gateway_child.shutdown().await;
    let research_child = spawn_gateway_on(
        &daemon,
        port,
        &[
            "--scope".to_string(),
            "agent".to_string(),
            "--agent".to_string(),
            "research".to_string(),
        ],
    )
    .await?;
    refused(
        &refresh(&root, &[]),
        "refresh the store directory from a mount re-served as agent:research",
        "fs_binding_mismatch",
    );
    assert_eq!(manifest(&root)["generation"], 2);
    assert_eq!(registered(&root)["generation"], 2);

    // The agent's own directory of the same URL is bound to the agent; its
    // credential reaches the mount and no file or record of the machine.
    let token = "MCPSTORE_TEST_FS_TOKEN";
    let secret = "fs-fixture-secret-7f3a".to_string();
    let research = temp_dir.join("research-fs");
    let published = run_fs(
        &home,
        &fs_publish_args(&mount, "agent", Some("research"), &research, Some(token)),
        &[(token, secret.clone())],
    );
    assert_success(&published, "publish the agent scope");
    assert_eq!(
        manifest(&research)["binding"],
        serde_json::json!({
            "scope": ScopeRef::Agent {
                agent_id: "research".to_string()
            },
            "client_id": null
        })
    );
    assert_eq!(
        published_text(&research, "resources/fixture/docs/readme"),
        "research: This is the MCPStore fixture resource."
    );
    assert_eq!(
        published_text(&root, "resources/fixture/docs/readme"),
        "store: This is the MCPStore fixture resource."
    );
    assert_eq!(registry()["bindings"].as_array().unwrap().len(), 2);
    for dir in [&root, &research] {
        for path in files_under(dir) {
            let bytes = std::fs::read(dir.join(&path))?;
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "{} holds the credential",
                dir.join(path).display()
            );
        }
    }
    assert!(!std::fs::read_to_string(&registry_file)?.contains(&secret));

    // With the gateway gone nothing is replaced, and the directory still
    // answers from its own files.
    let _ = research_child.shutdown().await;
    refused(
        &refresh(&research, &[(token, secret)]),
        "refresh with the gateway stopped",
        "the mount could not be reached",
    );
    assert_eq!(manifest(&research)["generation"], 1);
    fn searched(root: &Path, query: &str) -> Output {
        Command::new("bash")
            .arg(root.join("search"))
            .args(query.split_whitespace())
            .output()
            .expect("failed to run a published search entry")
    }
    for (root, query, paths) in [
        (&root, "greet", "tools/greet\n"),
        (&root, "readme", "resources/fixture/docs/readme\n"),
        (&root, "guide", "resources/fixture/docs/guide\n"),
        (&root, "--prompts fixture", "prompts/explain.json\n"),
        (&root, "nothing-matchable", ""),
    ] {
        let searched = searched(root, query);
        assert_success(&searched, "search");
        assert_eq!(text_of(&searched.stdout), paths, "{query}");
    }
    Ok(())
}

/// Run `mcpstore fs` as `run_fs` does, with `stdin` piped into it.
#[cfg(unix)]
fn run_fs_with_stdin(home: &Path, args: &[String], env: &[(&str, String)], stdin: &[u8]) -> Output {
    use std::io::Write as _;
    use std::process::Stdio;
    let mut command = Command::new(cli_bin());
    command
        .arg("fs")
        .args(args)
        .current_dir(repo_root())
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("failed to run mcpstore fs");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin)
        .expect("write stdin");
    child.wait_with_output().expect("mcpstore fs exit")
}

/// A published entry is a command: it runs its tool, its prompt and its search
/// through the mount its directory is bound to, from any directory, and the
/// service behind the gateway is asked exactly once per call. A mount re-served
/// for another scope, or gone, refuses or fails the entry without a call;
/// `--help`, `search` and the files themselves never need the mount.
#[cfg(unix)]
#[tokio::test]
async fn fs_entries_run_through_their_mount() -> TestResult {
    run_test_with_timeout(
        "fs_entries_run_through_their_mount",
        fs_entries_run_through_their_mount_inner(),
    )
    .await
}

#[cfg(unix)]
async fn fs_entries_run_through_their_mount_inner() -> TestResult {
    use std::cell::RefCell;
    use std::io::Write as _;
    use std::process::Stdio;

    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let call_log = temp_dir.join("calls.log");
    let template = ("MCPSTORE_FIXTURE_TEMPLATE", "1".to_string());
    for (args, step) in [
        (
            fixture_add_args(
                &config_path,
                "demo",
                &[
                    template.clone(),
                    ("MCPSTORE_FIXTURE_CALL_LOG", call_log.display().to_string()),
                    ("MCPSTORE_FIXTURE_FS", "1".to_string()),
                ],
            ),
            "add store demo",
        ),
        (
            fixture_add_agent_args(
                &config_path,
                "demo",
                "research",
                &[
                    template.clone(),
                    ("MCPSTORE_FIXTURE_LABEL", "research".to_string()),
                ],
            ),
            "add research demo",
        ),
    ] {
        assert_success(&run_cli(&args), step);
    }
    let daemon = TestDaemon::start(&[
        "--config-path".to_string(),
        config_path.display().to_string(),
    ])
    .await?;
    daemon.connect_service("demo", "scope=store").await?;
    daemon
        .connect_service("demo", "scope=agent&agent_id=research")
        .await?;
    let port = reserve_local_port();
    let mount = format!("http://127.0.0.1:{port}/mcp");
    let gateway_child = spawn_gateway_on(&daemon, port, &[]).await?;
    let home = temp_dir.join("home");
    let root = temp_dir.join("scope-fs");
    let publish_output = run_fs(
        &home,
        &fs_publish_args(&mount, "store", None, &root, None),
        &[],
    );
    assert_success(&publish_output, "publish the store scope");
    let elsewhere = temp_dir.join("elsewhere");
    std::fs::create_dir(&elsewhere)?;
    let entry = root.join("tools/greet");
    let text_of = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    // A shell runs an entry from another directory, as the user of `home`.
    let run = |entry: &Path, args: &[&str], stdin: &[u8]| -> Output {
        let mut child = Command::new(entry)
            .args(args)
            .current_dir(&elsewhere)
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|cause| panic!("failed to run {}: {cause}", entry.display()));
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(stdin)
            .expect("write stdin");
        child.wait_with_output().expect("entry exit")
    };
    // What the fixture was asked for, in order: the proof that a call reached
    // the service behind the gateway, and how often.
    let calls = || -> Vec<String> {
        std::fs::read_to_string(&call_log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("tool:") || line.starts_with("prompt:"))
            .map(str::to_owned)
            .collect()
    };
    let asked = RefCell::new(Vec::<String>::new());
    let greeting = |name: &str| format!("Hello, {name}!");
    // The run printed exactly `stdout`, said nothing on stderr and asked the
    // service once more.
    let ran = |entry: &Path, args: &[&str], stdin: &[u8], stdout: String| {
        let output = run(entry, args, stdin);
        assert!(
            output.status.success()
                && text_of(&output.stdout) == stdout
                && output.stderr.is_empty(),
            "{args:?}: status={}\nstdout=\n{}\nstderr=\n{}",
            output.status,
            text_of(&output.stdout),
            text_of(&output.stderr)
        );
        asked.borrow_mut().push("tool:greet".to_string());
        assert_eq!(calls(), *asked.borrow(), "{args:?}");
    };
    ran(&entry, &["--name=Ann"], b"", greeting("Ann"));
    // Spaces, both quote marks and non-ASCII are one value, and never shell.
    ran(
        &entry,
        &["--name", "Ann O'Brien \"雪\" $(printf WRONG)"],
        b"",
        greeting("Ann O'Brien \"雪\" $(printf WRONG)"),
    );
    ran(&entry, &[], b"{\"name\":\"Bea\"}\n", greeting("Bea"));
    ran(&entry, &["{\"name\":\"Cy\"}"], b"", greeting("Cy"));
    ran(&entry, &["--pretty", "--name=Ann"], b"", greeting("Ann"));
    ran(&entry, &["--", "--name=Di"], b"", greeting("Di"));
    // The service's own entry is the same command.
    ran(
        &root.join("demo/tools/greet"),
        &["--name=Eve"],
        b"",
        greeting("Eve"),
    );
    // The output is another command's input.
    let piped = Command::new("bash")
        .arg("-c")
        .arg(format!("'{}' --name=Ann | tr a-z A-Z", entry.display()))
        .current_dir(&elsewhere)
        .env("HOME", &home)
        .output()?;
    assert!(
        piped.status.success()
            && text_of(&piped.stdout) == greeting("Ann").to_uppercase()
            && piped.stderr.is_empty(),
        "pipe: status={}\nstdout={:?}\nstderr={:?}",
        piped.status,
        piped.stdout,
        piped.stderr
    );
    asked.borrow_mut().push("tool:greet".to_string());
    assert_eq!(calls(), *asked.borrow());

    // A wrong use is said on stderr, exit 2, and nothing is asked.
    for (args, message) in [
        (&["--help=1"][..], "--help takes no value.\n"),
        (&["--pretty=maybe"][..], "--pretty expects true or false.\n"),
        (&["--", "--"][..], "Expected a name after --.\n"),
        (
            &["--name=Ann", "Bea"],
            "Expected an option of the form --name VALUE or --name=VALUE.\n",
        ),
        (
            &["Ann"],
            "expected a JSON object: expected value at line 1 column 1\n",
        ),
    ] {
        let output = run(&entry, args, b"");
        assert_eq!(
            (
                output.status.code(),
                text_of(&output.stdout),
                text_of(&output.stderr)
            ),
            (
                Some(2),
                String::new(),
                format!("{message}Run this tool with --help for usage.\n")
            ),
            "{args:?}"
        );
    }
    assert_eq!(calls(), *asked.borrow());

    // `--help` is the entry's own header, byte for byte.
    let header = published_text(&root, "tools/greet")
        .lines()
        .skip(1)
        .take_while(|line| line.starts_with('#'))
        .map(|line| line.strip_prefix("# ").unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert!(header.starts_with("NAME\n  greet\n"), "{header}");
    let helped = run(&entry, &["--help"], b"");
    assert_eq!(
        (
            helped.status.code(),
            text_of(&helped.stdout),
            text_of(&helped.stderr)
        ),
        (Some(0), header.clone(), String::new())
    );
    assert_eq!(calls(), *asked.borrow());

    // The search entry answers `--help` with its usage: an entry hands its
    // words over as the command line's values, behind `--`, and a query that
    // is spelled like an option stays a query. Nothing is asked for either.
    let search_entry = root.join("search");
    let searched = |args: &[&str]| -> (Option<i32>, String, String) {
        let output = run(&search_entry, args, b"");
        (
            output.status.code(),
            text_of(&output.stdout),
            text_of(&output.stderr),
        )
    };
    assert_eq!(
        searched(&["--help"]),
        (
            Some(0),
            "Usage: search [--tools] [--resources] [--skills] [--prompts] [--] QUERY\nSearch \
             names and descriptions for a case-insensitive literal substring.\nPrint matching \
             paths relative to the published root.\n"
                .to_owned(),
            String::new()
        )
    );
    assert_eq!(
        searched(&["--", "--help"]),
        (Some(0), String::new(), String::new())
    );
    assert_eq!(calls(), *asked.borrow());

    // What the wire states decides stdout: structured content, or else the
    // content array, as one JSON line; `--pretty` indents the line.
    let line = |entry: &Path, args: &[&str], stdin: &[u8], tool: &str| -> serde_json::Value {
        let output = run(entry, args, stdin);
        let stdout = text_of(&output.stdout);
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{args:?}: status={}\nstdout=\n{stdout}\nstderr=\n{}",
            output.status,
            text_of(&output.stderr)
        );
        assert!(
            stdout.ends_with('\n') && !stdout[..stdout.len() - 1].contains('\n'),
            "{args:?}: {stdout}"
        );
        asked.borrow_mut().push(format!("tool:{tool}"));
        assert_eq!(calls(), *asked.borrow(), "{args:?}");
        serde_json::from_str(&stdout[..stdout.len() - 1]).expect("one line of JSON")
    };
    let bundle = root.join("tools/bundle");
    assert_eq!(
        line(&bundle, &["--name=Ann"], b"", "bundle"),
        serde_json::json!({"name": "Ann", "none": null})
    );
    // A tool that declares parameters takes them from standard input as one
    // JSON object: `{}` leaves them at their defaults.
    assert_eq!(
        line(&bundle, &[], b"{}\n", "bundle"),
        serde_json::json!({"name": "x", "none": null})
    );
    let parts = line(&root.join("tools/parts"), &["--name=Ann"], b"", "parts");
    assert_eq!(parts.as_array().map(Vec::len), Some(2), "{parts}");
    assert_eq!(parts[0]["type"], "text");
    assert_eq!(parts[0]["text"], "first Ann");
    assert_eq!(parts[1]["type"], "image");
    assert_eq!(parts[1]["data"], "AAEC");
    assert_eq!(parts[1]["mimeType"], "image/png");
    // A tool that declares no parameters sends `{}` when it is given nothing.
    assert_eq!(
        line(&root.join("tools/blank"), &[], b"", "blank"),
        serde_json::json!([])
    );
    let output = run(&bundle, &["--pretty", "--name=Ann"], b"");
    assert_eq!(
        (
            output.status.code(),
            text_of(&output.stdout),
            text_of(&output.stderr)
        ),
        (
            Some(0),
            "{\n  \"name\": \"Ann\",\n  \"none\": null\n}\n".to_string(),
            String::new()
        )
    );
    asked.borrow_mut().push("tool:bundle".to_string());
    assert_eq!(calls(), *asked.borrow());

    // A tool that reports an error in its result: the whole result on stdout,
    // exit 1, nothing on stderr; the service was asked once and keeps
    // answering.
    let refused = run(&root.join("tools/refuse"), &["--reason=because"], b"");
    assert_eq!(
        (refused.status.code(), refused.stderr.is_empty()),
        (Some(1), true),
        "{}",
        text_of(&refused.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&refused.stdout)?;
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["content"][0]["text"], "refused: because", "{result}");
    asked.borrow_mut().push("tool:refuse".to_string());
    assert_eq!(calls(), *asked.borrow());
    ran(&entry, &["--name=Ann"], b"", greeting("Ann"));

    // A prompt is rendered by the mount: without arguments, from a file, or
    // from standard input; `--pretty` indents.
    let prompt_entry = root.join("prompts/explain.json");
    let strings =
        |words: &[&str]| -> Vec<String> { words.iter().map(|word| word.to_string()).collect() };
    let rendered = |args: &[String], stdin: &[u8]| -> serde_json::Value {
        let output = run_fs_with_stdin(&home, args, &[], stdin);
        assert!(
            output.status.success(),
            "{args:?}: status={}\nstdout=\n{}\nstderr=\n{}",
            output.status,
            text_of(&output.stdout),
            text_of(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        asked.borrow_mut().push("prompt:explain".to_string());
        assert_eq!(calls(), *asked.borrow(), "{args:?}");
        serde_json::from_slice(&output.stdout).expect("the prompt result as JSON")
    };
    let text_of_prompt = |prompt: &serde_json::Value| -> String {
        prompt["messages"][0]["content"]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no message in {prompt}"))
            .to_string()
    };
    let entry_arg = prompt_entry.display().to_string();
    let no_arguments = rendered(&strings(&["render", &entry_arg]), b"");
    assert_eq!(
        text_of_prompt(&no_arguments),
        "Explain overview via fixture prompt."
    );
    let arguments = temp_dir.join("args.json");
    std::fs::write(&arguments, "{\"topic\":\"fs\"}")?;
    let file_arg = arguments.display().to_string();
    let from_file = rendered(
        &strings(&["render", &entry_arg, "--args-file", &file_arg]),
        b"",
    );
    assert_eq!(text_of_prompt(&from_file), "Explain fs via fixture prompt.");
    let from_stdin = rendered(
        &strings(&["render", &entry_arg, "--pretty", "--args-file", "-"]),
        "{\"topic\":\"snow 雪和\"}\n".as_bytes(),
    );
    assert_eq!(
        text_of_prompt(&from_stdin),
        "Explain snow 雪和 via fixture prompt."
    );
    let pretty = run_fs_with_stdin(
        &home,
        &strings(&["render", &entry_arg, "--pretty", "--args-file", "-"]),
        &[],
        "{\"topic\":\"snow 雪和\"}\n".as_bytes(),
    );
    assert!(
        pretty.stdout.starts_with(b"{\n  ") && pretty.stdout.ends_with(b"}\n"),
        "{}",
        text_of(&pretty.stdout)
    );
    asked.borrow_mut().push("prompt:explain".to_string());
    assert_eq!(calls(), *asked.borrow());
    // The service's own prompt file is the same prompt.
    let service_prompt = root.join("demo/prompts/explain.json");
    let service_arg = service_prompt.display().to_string();
    let from_service = rendered(&strings(&["render", &service_arg]), b"");
    assert_eq!(from_service, no_arguments);

    // `fs invoke` runs an entry without its script, with the same words, and
    // `--entry` with what the Bash entry hands over.
    let entry_arg = entry.display().to_string();
    for words in [
        strings(&["invoke", &entry_arg, "--", "--name=Ann"]),
        strings(&["invoke", &entry_arg, "--name=Ann"]),
        strings(&["invoke", &entry_arg, "--pretty", "--name=Ann"]),
        strings(&[
            "invoke",
            &entry_arg,
            "--entry",
            "--",
            "--fields",
            "name",
            "string",
            "Ann",
        ]),
    ] {
        let output = run_fs(&home, &words, &[]);
        assert!(
            output.status.success()
                && text_of(&output.stdout) == greeting("Ann")
                && output.stderr.is_empty(),
            "{words:?}: status={}\nstdout=\n{}\nstderr=\n{}",
            output.status,
            text_of(&output.stdout),
            text_of(&output.stderr)
        );
        asked.borrow_mut().push("tool:greet".to_string());
        assert_eq!(calls(), *asked.borrow(), "{words:?}");
    }
    // `fs search` is the search entry without its script.
    let search_arg = search_entry.display().to_string();
    let searched = run_fs(&home, &strings(&["search", &search_arg, "greet"]), &[]);
    assert_eq!(
        (searched.status.code(), text_of(&searched.stdout)),
        (Some(0), "tools/greet\n".to_string())
    );
    // A query spelled like an option takes the entry's own `--`, behind the
    // one that ends this command line's options; the usage is what the words
    // `--help` alone ask for.
    let literal = run_fs(
        &home,
        &strings(&["search", &search_arg, "--", "--", "--help"]),
        &[],
    );
    assert_eq!(
        (literal.status.code(), text_of(&literal.stdout)),
        (Some(0), String::new())
    );
    let usage = run_fs(&home, &strings(&["search", &search_arg, "--", "--help"]), &[]);
    assert_eq!(
        (usage.status.code(), text_of(&usage.stdout)),
        (
            Some(0),
            "Usage: search [--tools] [--resources] [--skills] [--prompts] [--] QUERY\nSearch \
             names and descriptions for a case-insensitive literal substring.\nPrint matching \
             paths relative to the published root.\n"
                .to_owned()
        )
    );

    // Given nothing, a direct call reads standard input as the entry does:
    // `{}` for a tool that declares no parameters, and for one that declares
    // some a wrong use, said once and asked nowhere.
    let outcome = |output: &Output| {
        (
            output.status.code(),
            text_of(&output.stdout),
            text_of(&output.stderr),
        )
    };
    let blank_arg = root.join("tools/blank").display().to_string();
    let output = run_fs_with_stdin(&home, &strings(&["invoke", &blank_arg]), &[], b"");
    assert_eq!(
        outcome(&output),
        (Some(0), "[]\n".to_string(), String::new())
    );
    asked.borrow_mut().push("tool:blank".to_string());
    assert_eq!(calls(), *asked.borrow());
    let output = run_fs_with_stdin(&home, &strings(&["invoke", &entry_arg]), &[], b"");
    assert_eq!(
        outcome(&output),
        (
            Some(2),
            String::new(),
            "expected a JSON object on stdin; use {} for a call with no arguments\nRun this tool \
             with --help for usage.\n"
                .to_string()
        )
    );
    assert_eq!(calls(), *asked.borrow());

    // A Windows entry's envelope is read from the pipe it named, by number,
    // and the standard input behind it only once the words call for it. The
    // envelope arrives on a descriptor of its own, as a Windows entry's pipe
    // is a handle of its own.
    let over_a_pipe =
        |command: &str, entry: &Path, words: &[&str], piped: Option<&[u8]>, stdin: &str| {
            use base64::Engine as _;
            let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
            let envelope = format!(
                "{{\"args\":\"{}\",\"stdin\":{}}}",
                encode(
                    words
                        .iter()
                        .map(|word| format!("{word}\0"))
                        .collect::<String>()
                        .as_bytes()
                ),
                piped.map_or("null".to_owned(), |piped| format!("\"{}\"", encode(piped)))
            );
            let (reader, mut writer) = std::io::pipe().unwrap();
            writer.write_all(envelope.as_bytes()).unwrap();
            drop(writer);
            // The output goes to files: the process that keeps the standard input
            // open outlives the call, and must not be waited for here.
            let (out, err) = (temp_dir.join("pipe.out"), temp_dir.join("pipe.err"));
            let mut child = Command::new("bash")
                .arg("-c")
                .arg(format!(
                    "exec 3<&0 {}; exec '{}' fs {command} --pipe 3 \"$1\"",
                    stdin,
                    cli_bin().display()
                ))
                .arg("entry")
                .arg(entry)
                .current_dir(repo_root())
                .env("HOME", &home)
                .stdin(reader)
                .stdout(Stdio::from(std::fs::File::create(&out).unwrap()))
                .stderr(Stdio::from(std::fs::File::create(&err).unwrap()))
                .spawn()
                .unwrap();
            // A call whose words are complete does not wait for the input behind
            // it: still running ten seconds later is having read it.
            let started = std::time::Instant::now();
            while child.try_wait().unwrap().is_none() {
                assert!(
                    started.elapsed() < std::time::Duration::from_secs(10),
                    "fs {command} {words:?} waited for standard input"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            (
                child.wait().unwrap().code(),
                std::fs::read_to_string(&out).unwrap(),
                std::fs::read_to_string(&err).unwrap(),
            )
        };
    // An open standard input nobody writes to, as a person's console is.
    let silent = "< <(sleep 30 2>&-)";
    let arguments = temp_dir.join("greet.json");
    std::fs::write(&arguments, "{\"name\":\"Cy\"}\n")?;
    let from_file = format!("< '{}'", arguments.display());
    let answered = |name: &str| (Some(0), greeting(name), String::new());
    for (words, piped, stdin, name) in [
        (&["-"][..], None, from_file.as_str(), "Cy"),
        (&["--name=Ann"][..], None, silent, "Ann"),
        (&[][..], Some(&b"{\"name\":\"Bea\"}\n"[..]), silent, "Bea"),
    ] {
        let output = over_a_pipe("invoke", &entry, words, piped, stdin);
        assert_eq!(output, answered(name), "{words:?}");
        asked.borrow_mut().push("tool:greet".to_string());
        assert_eq!(calls(), *asked.borrow(), "{words:?}");
    }
    assert_eq!(
        over_a_pipe("invoke", &entry, &["--help"], None, silent),
        (Some(0), header.clone(), String::new())
    );
    assert_eq!(
        over_a_pipe("search", &search_entry, &["greet"], Some(b""), silent),
        (Some(0), "tools/greet\n".to_string(), String::new())
    );
    assert_eq!(calls(), *asked.borrow());

    // Words next to `--pipe` are refused by the command line: a Windows
    // entry's words come over its pipe only.
    for words in [
        strings(&["invoke", "--pipe", "0", &entry_arg, "--name=Ann"]),
        strings(&["search", "--pipe", "0", &search_arg, "greet"]),
    ] {
        let output = run_fs(&home, &words, &[]);
        assert_eq!(output.status.code(), Some(2), "{words:?}");
        assert!(output.stdout.is_empty(), "{words:?}");
        assert!(text_of(&output.stderr).contains("--pipe"), "{words:?}");
    }
    assert_eq!(calls(), *asked.borrow());

    // A call the service rejects before the tool runs is an error result too:
    // exit 1, the result on stdout, nothing on stderr, and the service's own
    // log unchanged. The entry does not ask again.
    let failed = run(&entry, &[], b"{}\n");
    assert_eq!(
        (failed.status.code(), failed.stderr.is_empty()),
        (Some(1), true),
        "{}",
        text_of(&failed.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&failed.stdout)?;
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(calls(), *asked.borrow());

    // The same URL served for another scope is another surface: the store's
    // entry is refused by the gateway, and nothing is asked.
    let _ = gateway_child.shutdown().await;
    let research_child = spawn_gateway_on(
        &daemon,
        port,
        &[
            "--scope".to_string(),
            "agent".to_string(),
            "--agent".to_string(),
            "research".to_string(),
        ],
    )
    .await?;
    let refused = run(&entry, &["--name=Ann"], b"");
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stdout.is_empty());
    let stderr = text_of(&refused.stderr);
    assert!(
        stderr.contains("fs_binding_mismatch") && stderr.contains(&entry.display().to_string()),
        "{stderr}"
    );
    assert_eq!(calls(), *asked.borrow());

    // With the gateway gone the entry fails, says why, and asks nothing;
    // `--help`, `search` and the files still answer from the directory.
    let _ = research_child.shutdown().await;
    let gone = run(&entry, &["--name=Ann"], b"");
    assert_eq!(gone.status.code(), Some(1));
    assert!(gone.stdout.is_empty());
    assert!(
        text_of(&gone.stderr).contains("the mount could not be reached"),
        "{}",
        text_of(&gone.stderr)
    );
    assert_eq!(calls(), *asked.borrow());
    let helped = run(&entry, &["--help"], b"");
    assert_eq!(
        (helped.status.code(), text_of(&helped.stdout)),
        (Some(0), header)
    );
    let searched = Command::new("bash")
        .arg(root.join("search"))
        .args(["readme"])
        .current_dir(&elsewhere)
        .env("HOME", &home)
        .output()?;
    assert_eq!(
        (searched.status.code(), text_of(&searched.stdout)),
        (Some(0), "resources/fixture/docs/readme\n".to_string())
    );
    assert_eq!(
        published_text(&root, "resources/fixture/docs/readme"),
        "This is the MCPStore fixture resource."
    );
    assert_eq!(calls(), *asked.borrow());

    // A directory this machine did not publish is refused before any request.
    let stranger = temp_dir.join("stranger");
    std::fs::create_dir(&stranger)?;
    let copied = stranger.join("greet");
    std::fs::copy(&entry, &copied)?;
    let output = Command::new("bash")
        .arg(&copied)
        .args(["--name=Ann"])
        .current_dir(&elsewhere)
        .env("HOME", &home)
        .output()?;
    assert_eq!(
        (output.status.code(), text_of(&output.stderr)),
        (
            Some(2),
            format!(
                "{}: is not inside a directory this machine published with `mcpstore fs \
                 publish`. A directory copied from another machine carries no binding: publish \
                 it again\n",
                copied.display()
            )
        ),
        "{}",
        text_of(&output.stderr)
    );
    assert_eq!(calls(), *asked.borrow());
    Ok(())
}
