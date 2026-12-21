use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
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

#[tokio::test]
async fn gateway_hot_add_serves_agent_scopes_without_disturbing_live_mounts() -> TestResult {
    run_test_with_timeout(
        "gateway_hot_add_serves_agent_scopes_without_disturbing_live_mounts",
        gateway_hot_add_serves_agent_scopes_without_disturbing_live_mounts_inner(),
    )
    .await
}

/// The daemon face hot-adds agent mounts onto a running gateway. While the
/// hot-adds run, an in-test watchdog probes the proxy's `/health` with its
/// own request timeout: the daemon wedging — even without crashing — fails
/// the test, independent of any timer inside the process under test.
async fn gateway_hot_add_serves_agent_scopes_without_disturbing_live_mounts_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    for (name, agent, label) in [
        ("store-svc", None, "STORE"),
        ("agent-a", Some("hot-a"), "AGENTA"),
        ("agent-b", Some("hot-b"), "AGENTB"),
    ] {
        let args = match agent {
            Some(agent) => fixture_add_agent_args(
                &config_path,
                name,
                agent,
                &[("MCPSTORE_FIXTURE_LABEL", label.to_string())],
            ),
            None => fixture_add_args(
                &config_path,
                name,
                &[("MCPSTORE_FIXTURE_LABEL", label.to_string())],
            ),
        };
        assert_success(&run_cli(&args), &format!("add {name}"));
    }

    let daemon = TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
        .await?;
    // A non-empty ledger is the production state that arms reconcile pruning:
    // any deployment that ever wired a client has one.
    daemon.seed_wired_ledger(&["seed-client"])?;
    daemon.connect_service("store-svc", "scope=store").await?;
    daemon.connect_service("agent-a", "scope=agent&agent_id=hot-a").await?;
    daemon.connect_service("agent-b", "scope=agent&agent_id=hot-b").await?;
    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let mount_url = |path: &str| format!("http://127.0.0.1:{}/mcp{path}", gateway_child.port);
    let store_client = connect_http_client(&mount_url("")).await?;
    assert_eq!(call_greet(&store_client, "Before").await?, "STORE: Hello, Before!");

    let core_url = daemon.core_url();
    // Probe the proxy's /health: it forwards to the runtime's mount-reading
    // health route, so a wedged hot-add freezes the probe too. The daemon's
    // own liveness route does not touch the mount registry and would keep
    // answering through the deadlock.
    let probe_url = format!("http://127.0.0.1:{}/health", gateway_child.port);
    let watchdog_url = probe_url.clone();
    let health_failures: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let probes = Arc::new(AtomicU64::new(0));
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    // Second receiver for the CLI probe below; the HTTP watchdog moves this one.
    let mut cli_stop = stop_rx.clone();
    // The hot-add window opens here, before any probe task exists, so the
    // CLI probe's first call is always at-or-after the window's opening edge.
    let window_t0 = std::time::Instant::now();
    let window_open_ms = window_t0.elapsed().as_millis();
    let watchdog_failures = Arc::clone(&health_failures);
    let watchdog_probes = Arc::clone(&probes);
    let watchdog = tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("watchdog client");
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                _ = stop_rx.changed() => break,
            }
            watchdog_probes.fetch_add(1, Ordering::SeqCst);
            match client.get(&watchdog_url).send().await {
                Ok(response) if response.status().is_success() => {}
                Ok(response) => watchdog_failures
                    .lock()
                    .expect("watchdog lock")
                    .push(format!("health answered {}", response.status())),
                Err(error) => watchdog_failures
                    .lock()
                    .expect("watchdog lock")
                    .push(format!("health probe failed: {error}")),
            }
        }
    });

    // CLI process-level probe: every beat spawns the real `mcpstore` binary
    // and drives a read-only `list` through the daemon's kernel socket — the
    // entry face that socket-based tooling shares with the hot-adds. A daemon
    // wedged by a hot-add must show up here as a recorded per-step timeout
    // (the probe owns its deadline and kills the hung child), never as a
    // test-side hang. The first probe fires immediately so a CLI call is
    // always in flight while the hot-add window below is open.
    let cli_events: Arc<std::sync::Mutex<Vec<(u128, u128, bool, String)>>> = Default::default();
    let cli_env = daemon.cli_kernel_env();
    let cli_home = daemon.data_dir.join("home");
    let cli_bin = cli_bin();
    let cli_events_task = Arc::clone(&cli_events);
    let cli_watchdog = tokio::spawn(async move {
        loop {
            let started_at = window_t0.elapsed().as_millis();
            let attempt = tokio::time::timeout(
                Duration::from_secs(15),
                tokio::process::Command::new(&cli_bin)
                    .args(["list", "--output", "json"])
                    .current_dir(repo_root())
                    .envs(
                        cli_env
                            .iter()
                            .map(|(key, value)| (key.as_str(), value.as_os_str())),
                    )
                    .env("HOME", &cli_home)
                    .env_remove("DYLD_FALLBACK_LIBRARY_PATH")
                    .kill_on_drop(true)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .expect("failed to spawn mcpstore cli probe")
                    .wait_with_output(),
            )
            .await;
            let finished_at = window_t0.elapsed().as_millis();
            let (ok, detail) = match attempt {
                Ok(Ok(output)) => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let snippet: String = stdout.chars().take(160).collect();
                    let served = serde_json::from_str::<serde_json::Value>(&stdout)
                        .ok()
                        .map(|value| {
                            value["services"]
                                .as_array()
                                .map(|services| {
                                    services
                                        .iter()
                                        .any(|service| service["service_name"] == "store-svc")
                                })
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if output.status.success() && served {
                        (true, "list answered, store-svc served".to_string())
                    } else {
                        (
                            false,
                            format!(
                                "status={} served_store_svc={served} stdout={snippet}",
                                output.status
                            ),
                        )
                    }
                }
                Ok(Err(error)) => (false, format!("cli spawn/wait failed: {error}")),
                Err(_) => (
                    false,
                    "no answer within 15s; probe child killed".to_string(),
                ),
            };
            cli_events_task
                .lock()
                .expect("cli probe lock")
                .push((started_at, finished_at - started_at, ok, detail));
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                _ = cli_stop.changed() => break,
            }
        }
    });

    // Duplicate and concurrent hot-adds: the same agent twice plus a second
    // agent, all while the generic mount keeps serving.
    let ensure = |agent_id: &str| {
        let client = reqwest::Client::new();
        let url = format!("{core_url}/gateway/ensure?scope=agent&agent_id={agent_id}");
        async move { client.post(url).send().await }
    };
    let (first, duplicate, second) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(20), ensure("hot-a")),
        tokio::time::timeout(Duration::from_secs(20), ensure("hot-a")),
        tokio::time::timeout(Duration::from_secs(20), ensure("hot-b")),
    );
    for (step, outcome) in [
        ("ensure hot-a (first)", first),
        ("ensure hot-a (duplicate)", duplicate),
        ("ensure hot-b", second),
    ] {
        let response = outcome.map_err(|_| format!("{step} did not answer within 20s"))??;
        assert!(
            response.status().is_success(),
            "{step} failed: {} {}",
            response.status(),
            response.text().await.unwrap_or_default()
        );
    }

    // The hot-added mounts route immediately, each scoped to its own agent.
    let agent_a_client = connect_http_client(&mount_url("/hot-a")).await?;
    let agent_b_client = connect_http_client(&mount_url("/hot-b")).await?;
    assert_eq!(call_greet(&agent_a_client, "A").await?, "AGENTA: Hello, A!");
    assert_eq!(call_greet(&agent_b_client, "B").await?, "AGENTB: Hello, B!");
    // The generic mount keeps serving the store scope throughout.
    assert_eq!(call_greet(&store_client, "After").await?, "STORE: Hello, After!");

    // A structured request error must leave the face untouched.
    let missing_agent = reqwest::Client::new()
        .post(format!("{core_url}/gateway/ensure?scope=agent"))
        .send()
        .await?;
    assert!(
        !missing_agent.status().is_success(),
        "ensure without agent_id must fail, got {}",
        missing_agent.status()
    );
    assert_eq!(call_greet(&store_client, "Final").await?, "STORE: Hello, Final!");

    // The projection list counts every served mount: generic + both hot scopes.
    let served = reqwest::Client::new()
        .get(&probe_url)
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?;
    assert_eq!(
        served["data"]["mounts"].as_u64(),
        Some(4),
        "projection must cover generic + wired seed + both hot scopes: {served}"
    );
    // The hot-add window stays open until the ensures have answered, both hot
    // mounts route, and the projection confirms every mount: that whole span
    // is the daemon-side hot-add activity the CLI probes must survive.
    let window_close_ms = window_t0.elapsed().as_millis();

    // Sustained live traffic spanning more than one reconciliation interval:
    // the ledger diff must not prune runtime-owned hot scopes.
    for beat in 0..7 {
        assert_eq!(
            call_greet(&store_client, &format!("Beat{beat}")).await?,
            format!("STORE: Hello, Beat{beat}!")
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert_eq!(call_greet(&agent_a_client, "PostTick").await?, "AGENTA: Hello, PostTick!");
    assert_eq!(call_greet(&agent_b_client, "PostTick").await?, "AGENTB: Hello, PostTick!");

    stop_tx.send(true).ok();
    watchdog.await.ok();
    let failures = health_failures.lock().expect("watchdog lock").clone();
    let probe_count = probes.load(Ordering::SeqCst);
    assert!(
        probe_count >= 6,
        "watchdog barely ran ({probe_count} probes); scenario not exercised"
    );
    assert!(
        failures.is_empty(),
        "daemon face stalled during hot-add ({probe_count} probes): {failures:?}"
    );

    // The CLI face must have kept answering real process-level calls across
    // the same span: at least one call overlapped the hot-add window, every
    // call answered with the store scope served, and none hit the probe's
    // own deadline.
    cli_watchdog.await.ok();
    let cli_probe_log = cli_events.lock().expect("cli probe lock").clone();
    for (started_at, duration_ms, ok, detail) in &cli_probe_log {
        println!("cli-probe start_ms={started_at} dur_ms={duration_ms} ok={ok} {detail}");
    }
    let cli_overlaps = cli_probe_log
        .iter()
        .filter(|(started_at, duration_ms, _, _)| {
            *started_at <= window_close_ms && started_at + duration_ms >= window_open_ms
        })
        .count();
    let cli_failures: Vec<&String> = cli_probe_log
        .iter()
        .filter(|(_, _, ok, _)| !ok)
        .map(|(_, _, _, detail)| detail)
        .collect();
    println!(
        "cli-probe summary: total={} window_overlap={cli_overlaps} window_ms=[{window_open_ms},{window_close_ms}]",
        cli_probe_log.len()
    );
    assert!(
        cli_overlaps >= 1,
        "no CLI call overlapped the hot-add window \
         (window_ms=[{window_open_ms},{window_close_ms}], {} CLI calls)",
        cli_probe_log.len()
    );
    assert!(
        cli_probe_log.len() >= 3 && cli_failures.is_empty(),
        "CLI face stalled during hot-add ({} CLI calls, {cli_overlaps} overlapped the window): {cli_failures:?}",
        cli_probe_log.len()
    );

    // Proxy cold start on the same port (production restarts keep the
    // configured port): the backend runtime's launch contract still matches,
    // so the fresh proxy serves the ensured scopes without another ensure.
    let proxy_port = gateway_child.port;
    let _ = gateway_child.shutdown().await;
    let gateway_child = spawn_gateway_on(&daemon, proxy_port, &[]).await?;
    let mount_url = |path: &str| format!("http://127.0.0.1:{}/mcp{path}", gateway_child.port);
    let store_client = connect_http_client(&mount_url("")).await?;
    let agent_a_client = connect_http_client(&mount_url("/hot-a")).await?;
    let agent_b_client = connect_http_client(&mount_url("/hot-b")).await?;
    assert_eq!(call_greet(&store_client, "Reborn").await?, "STORE: Hello, Reborn!");
    assert_eq!(call_greet(&agent_a_client, "Reborn").await?, "AGENTA: Hello, Reborn!");
    assert_eq!(call_greet(&agent_b_client, "Reborn").await?, "AGENTB: Hello, Reborn!");

    agent_a_client.cancel().await?;
    agent_b_client.cancel().await?;
    store_client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_deactivation_reclaims_same_name_scope_paths() -> TestResult {
    run_test_with_timeout(
        "gateway_deactivation_reclaims_same_name_scope_paths",
        gateway_deactivation_reclaims_same_name_scope_paths_inner(),
    )
    .await
}

/// A launch agent whose name matches a wired client: the scope mount build is
/// skipped at startup (the wired mount already serves the path) and the path
/// stays ledger-governed. Deactivating that client must reclaim the route —
/// a runtime claim taken from the launch argument alone would exempt the
/// wired mount from pruning and keep serving the deactivated client.
#[cfg(unix)]
async fn gateway_deactivation_reclaims_same_name_scope_paths_inner() -> TestResult {
    use reqwest::StatusCode;
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    for (name, agent, label) in [
        ("claude-svc", "claude", "CLAUDE"),
        ("control-svc", "control", "CONTROL"),
    ] {
        assert_success(
            &run_cli(&fixture_add_agent_args(
                &config_path,
                name,
                agent,
                &[("MCPSTORE_FIXTURE_LABEL", label.to_string())],
            )),
            &format!("add {name}"),
        );
    }
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&["claude", "control"])?;
    daemon
        .connect_service("claude-svc", "scope=agent&agent_id=claude")
        .await?;
    daemon
        .connect_service("control-svc", "scope=agent&agent_id=control")
        .await?;
    // The launch scope `claude` collides with the wired client of the same id.
    let gateway_child = spawn_gateway(
        &daemon,
        &["--agent-scopes".to_string(), "claude".to_string()],
    )
    .await?;
    let mount_url = |path: &str| format!("http://127.0.0.1:{}/mcp{path}", gateway_child.port);
    let claude_client = connect_http_client(&mount_url("/claude")).await?;
    let control_client = connect_http_client(&mount_url("/control")).await?;
    assert_eq!(call_greet(&claude_client, "A").await?, "CLAUDE: Hello, A!");
    assert_eq!(call_greet(&control_client, "B").await?, "CONTROL: Hello, B!");

    // Control: an ordinary wired client goes away and stays away.
    let response = daemon.set_client_activation("control", false).await?;
    assert!(
        response["error"].is_null(),
        "deactivate control failed: {response}"
    );
    wait_for_catalog_status(&mount_url("/control"), StatusCode::NOT_FOUND).await?;

    // The regression: the same-named client's route must be reclaimed too,
    // not exempted by its launch-scope name.
    let response = daemon.set_client_activation("claude", false).await?;
    assert!(
        response["error"].is_null(),
        "deactivate claude failed: {response}"
    );
    wait_for_catalog_status(&mount_url("/claude"), StatusCode::NOT_FOUND).await?;

    // The launch argument must not resurrect the path: later reconciliations
    // keep both paths pruned.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let status = catalog_status(&mount_url("/claude")).await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "deactivated claude mount must stay pruned"
    );

    // Launch-time coverage must not fake it either: an explicit hot-add for
    // the reclaimed scope actually rebuilds a caller-less mount instead of
    // answering ready while the path still 404s.
    let ensure = reqwest::Client::new()
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=claude",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        ensure.status().is_success(),
        "explicit ensure after deactivation failed: {} {}",
        ensure.status(),
        ensure.text().await.unwrap_or_default()
    );
    let status = catalog_status(&mount_url("/claude")).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "explicit hot-add must restore a serving mount"
    );
    let (_, catalog) = fs_catalog(&mount_url("/claude"), None).await?;
    assert!(
        catalog["binding"]["client_id"].is_null(),
        "the restored mount must be caller-less: {catalog}"
    );
    let ledger: serde_json::Value =
        serde_json::from_slice(&std::fs::read(temp_dir.join("gateway-wired.json"))?)?;
    assert!(
        ledger["entries"]
            .as_array()
            .is_some_and(|entries| entries.is_empty()),
        "hot-adding a scope must not touch the ledger: {ledger}"
    );

    claude_client.cancel().await?;
    control_client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_restart_boundary_first_request_serves_the_requested_scope() -> TestResult {
    run_test_with_timeout(
        "gateway_restart_boundary_first_request_serves_the_requested_scope",
        gateway_restart_boundary_first_request_serves_the_requested_scope_inner(),
    )
    .await
}

/// The stop/ensure boundary: stopping the proxy deliberately keeps the
/// daemon-owned backend, and the backend reuse must not answer the first
/// ensure for a reclaimed scope with a ready over its 404 path. From the
/// deactivated fork, an identical re-launch must spawn a NEW proxy whose
/// first catalog already serves the scope.
#[cfg(unix)]
async fn gateway_restart_boundary_first_request_serves_the_requested_scope_inner() -> TestResult {
    use reqwest::StatusCode;
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    for (name, agent, label) in [
        ("claude-svc", "claude", "CLAUDE"),
        ("control-svc", "control", "CONTROL"),
    ] {
        assert_success(
            &run_cli(&fixture_add_agent_args(
                &config_path,
                name,
                agent,
                &[("MCPSTORE_FIXTURE_LABEL", label.to_string())],
            )),
            &format!("add {name}"),
        );
    }
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&["claude", "control"])?;
    daemon
        .connect_service("claude-svc", "scope=agent&agent_id=claude")
        .await?;
    daemon
        .connect_service("control-svc", "scope=agent&agent_id=control")
        .await?;
    let gateway_child = spawn_gateway(
        &daemon,
        &["--agent-scopes".to_string(), "claude".to_string()],
    )
    .await?;
    let mount_url = |path: &str| format!("http://127.0.0.1:{}/mcp{path}", gateway_child.port);
    let claude_client = connect_http_client(&mount_url("/claude")).await?;
    let control_client = connect_http_client(&mount_url("/control")).await?;
    assert_eq!(call_greet(&claude_client, "A").await?, "CLAUDE: Hello, A!");

    // Reach the deactivated fork: both wired clients go away and stay away.
    for agent in ["control", "claude"] {
        let response = daemon.set_client_activation(agent, false).await?;
        assert!(
            response["error"].is_null(),
            "deactivate {agent} failed: {response}"
        );
        wait_for_catalog_status(&mount_url(&format!("/{agent}")), StatusCode::NOT_FOUND).await?;
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    let status = catalog_status(&mount_url("/claude")).await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "fork must be a 404");

    // Stop the proxy before any hot-add, then re-launch with identical
    // parameters. The retained backend answers the ensure; the requested
    // scope must be rebuilt onto it before the NEW proxy serves.
    let old_pid: u64 = reqwest::Client::new()
        .get(format!(
            "{}/gateway/status?port={}",
            daemon.core_url(),
            gateway_child.port
        ))
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?["data"]["pid"]
        .as_u64()
        .expect("status reports a pid");
    reqwest::Client::new()
        .post(format!("{}/gateway/stop", daemon.core_url()))
        .send()
        .await?
        .error_for_status()?;
    let status: serde_json::Value = reqwest::Client::new()
        .get(format!(
            "{}/gateway/status?port={}",
            daemon.core_url(),
            gateway_child.port
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(status["data"]["running"], false, "the proxy must be stopped");
    let ensure = reqwest::Client::new()
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=claude&port={}",
            daemon.core_url(),
            gateway_child.port
        ))
        .send()
        .await?;
    let status = ensure.status();
    let body = ensure.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "identical re-launch failed: {status} {body}"
    );
    let ensure: serde_json::Value = serde_json::from_str(&body)?;
    let new_pid = ensure["data"]["pid"].as_u64().expect("ensure reports a pid");
    assert_ne!(
        new_pid, old_pid,
        "a stopped proxy must be replaced, not resumed"
    );
    let (status, catalog) = fs_catalog(&mount_url("/claude"), None).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the new proxy's first request must already serve the scope"
    );
    assert!(
        catalog["binding"]["client_id"].is_null(),
        "the rebuilt mount must be caller-less: {catalog}"
    );
    let client = connect_http_client(&mount_url("/claude")).await?;
    assert_eq!(call_greet(&client, "R").await?, "CLAUDE: Hello, R!");
    client.cancel().await?;
    let ledger: serde_json::Value =
        serde_json::from_slice(&std::fs::read(temp_dir.join("gateway-wired.json"))?)?;
    assert!(
        ledger["entries"]
            .as_array()
            .is_some_and(|entries| entries.is_empty()),
        "the re-launch must not touch the ledger: {ledger}"
    );

    claude_client.cancel().await?;
    control_client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_colliding_scope_fails_the_first_fresh_launch() -> TestResult {
    run_test_with_timeout(
        "gateway_colliding_scope_fails_the_first_fresh_launch",
        gateway_colliding_scope_fails_the_first_fresh_launch_inner(),
    )
    .await
}

/// A fresh backend build skips scope mounts it cannot build (a downstream
/// tool colliding with a management tool). The first explicit launch for
/// that scope must report the collision instead of answering ready over the
/// missing path; without the collided surface the same scope builds and
/// serves.
#[cfg(unix)]
async fn gateway_colliding_scope_fails_the_first_fresh_launch_inner() -> TestResult {
    use reqwest::StatusCode;
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "hotfail-svc",
            "hotfail",
            &[
                ("MCPSTORE_FIXTURE_LABEL", "HOTFAIL".to_string()),
                ("MCPSTORE_FIXTURE_ROUTE_TOOL", "1".to_string()),
            ],
        )),
        "add hotfail-svc",
    );
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon
        .connect_service("hotfail-svc", "scope=agent&agent_id=hotfail")
        .await?;
    let port = reserve_local_port();
    // No proxy is up: this ensure builds a fresh backend, whose build skips
    // the colliding mount. The launch must fail on the very first request.
    let ensure = reqwest::Client::new()
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=hotfail&expose_tool=true&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    let status = ensure.status();
    let body = ensure.text().await.unwrap_or_default();
    assert!(
        !status.is_success(),
        "a colliding scope must fail the launch, not answer ready: {body}"
    );
    assert!(
        body.contains("collides"),
        "the failure must name the collision: {body}"
    );

    // Control: without the collided surface the scope builds and serves.
    let ensure = reqwest::Client::new()
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=hotfail&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        ensure.status().is_success(),
        "plain ensure failed: {} {}",
        ensure.status(),
        ensure.text().await.unwrap_or_default()
    );
    let mount_url = format!("http://127.0.0.1:{port}/mcp/hotfail");
    let (status, catalog) = fs_catalog(&mount_url, None).await?;
    assert_eq!(status, StatusCode::OK, "hotfail catalog must serve");
    assert!(
        catalog["binding"]["client_id"].is_null(),
        "the mount must be caller-less: {catalog}"
    );
    let client = connect_http_client(&mount_url).await?;
    assert_eq!(call_greet(&client, "R").await?, "HOTFAIL: Hello, R!");
    client.cancel().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_failed_launch_does_not_poison_later_activations() -> TestResult {
    run_test_with_timeout(
        "gateway_failed_launch_does_not_poison_later_activations",
        gateway_failed_launch_does_not_poison_later_activations_inner(),
    )
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_batch_ensure_failure_unwinds_the_mounts_it_added() -> TestResult {
    run_test_with_timeout(
        "gateway_batch_ensure_failure_unwinds_the_mounts_it_added",
        gateway_batch_ensure_failure_unwinds_the_mounts_it_added_inner(),
    )
    .await
}

/// A batch ensure that fails halfway on a REUSED backend must unwind the
/// mounts it already added: a residue mount is runtime-owned, so the same
/// client's later activation keeps reconciling against the failed launch's
/// exposure and fails forever ("Failed to reconcile gateway mount /mcp/good").
/// Replay scenario: the launch succeeds while the scopes are client-covered,
/// both clients are deactivated while the backend keeps running, hotfail's
/// scope then gains a downstream tool named after a management tool, and the
/// identical request re-runs — now the ensure really mounts, good lands,
/// hotfail's build fails over the ambiguous surface, and the whole launch
/// must come back out.
#[cfg(unix)]
async fn gateway_batch_ensure_failure_unwinds_the_mounts_it_added_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "hotfail-svc",
            "hotfail",
            &[("MCPSTORE_FIXTURE_LABEL", "HOTFAIL".to_string())],
        )),
        "add hotfail-svc",
    );
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "good-svc",
            "good",
            &[("MCPSTORE_FIXTURE_LABEL", "GOOD".to_string())],
        )),
        "add good-svc",
    );
    seed_agent_plugin(&config_path, "good")?;
    seed_agent_plugin(&config_path, "hotfail")?;
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    daemon
        .connect_service("hotfail-svc", "scope=agent&agent_id=hotfail")
        .await?;
    daemon
        .connect_service("good-svc", "scope=agent&agent_id=good")
        .await?;
    let port = reserve_local_port();
    let start = |daemon: &TestDaemon| {
        let url = format!(
            "{}/gateway/start?scope=store&agent_scopes=good,hotfail&expose_tool=true&port={port}",
            daemon.core_url()
        );
        async move { reqwest::Client::new().post(url).send().await }
    };
    // The proxy runs before any client is wired: the activations below
    // create client-owned mounts on this already-running backend. ensure
    // resolves into a ready gateway before answering. The launch carries
    // expose_tool so the runtime's own options (which hot-adds build with)
    // include the tool-route management family — that family is what the
    // colliding surface below trips over.
    let bare = reqwest::Client::new()
        .post(format!(
            "{}/gateway/ensure?scope=store&expose_tool=true&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        bare.status().is_success(),
        "bare launch must succeed: {} {}",
        bare.status(),
        bare.text().await.unwrap_or_default()
    );
    // First launch: both scopes are covered by client mounts — nothing to
    // add, nothing to collide.
    for id in ["good", "hotfail"] {
        let response = daemon.set_client_activation(id, true).await?;
        assert!(
            response["error"].is_null(),
            "activating {id} failed: {response}"
        );
    }
    wait_for_catalog_status(
        &format!("http://127.0.0.1:{port}/mcp/good"),
        reqwest::StatusCode::OK,
    )
    .await?;
    wait_for_catalog_status(
        &format!("http://127.0.0.1:{port}/mcp/hotfail"),
        reqwest::StatusCode::OK,
    )
    .await?;
    let first = start(&daemon).await?;
    assert!(
        first.status().is_success(),
        "covered launch must succeed: {} {}",
        first.status(),
        first.text().await.unwrap_or_default()
    );
    // Drain the coverage: deactivate both clients. The backend keeps
    // running — the replay below hits the same, now reused, runtime.
    for id in ["good", "hotfail"] {
        let response = daemon.set_client_activation(id, false).await?;
        assert!(
            response["error"].is_null(),
            "deactivating {id} failed: {response}"
        );
    }
    wait_for_catalog_status(
        &format!("http://127.0.0.1:{port}/mcp/good"),
        reqwest::StatusCode::NOT_FOUND,
    )
    .await?;
    wait_for_catalog_status(
        &format!("http://127.0.0.1:{port}/mcp/hotfail"),
        reqwest::StatusCode::NOT_FOUND,
    )
    .await?;

    // Give hotfail's scope a downstream tool named after a management tool:
    // the replay's hot-add of hotfail then cannot build (the surface would
    // be ambiguous), while good's still can. The second service joins the
    // same agent scope through the live definitions API — the daemon only
    // knows services declared at boot, plus what this API adds.
    let declarations: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path)?)?;
    let mut hotfail2 = declarations["mcpServers"]["hotfail-svc"].clone();
    hotfail2["env"]["MCPSTORE_FIXTURE_LABEL"] = serde_json::json!("HOTFAIL2");
    hotfail2["env"]["MCPSTORE_FIXTURE_ROUTE_TOOL"] = serde_json::json!("1");
    let added = reqwest::Client::new()
        .post(format!(
            "{}/services/hotfail2-svc",
            daemon.core_url()
        ))
        .json(&hotfail2)
        .send()
        .await?;
    assert!(
        added.status().is_success(),
        "adding hotfail2-svc must succeed: {} {}",
        added.status(),
        added.text().await.unwrap_or_default()
    );
    daemon
        .connect_service("hotfail2-svc", "scope=agent&agent_id=hotfail")
        .await?;

    // Identical replay on the reused backend: the ensure now really mounts —
    // good lands, hotfail's build fails, and the launch fails. The mounts
    // the loop added (good) must be unwound, not kept.
    let replay = start(&daemon).await?;
    let replay_status = replay.status();
    let replay_body = replay.text().await.unwrap_or_default();
    assert_eq!(
        replay_status,
        reqwest::StatusCode::INTERNAL_SERVER_ERROR,
        "the colliding replay must fail: {replay_status} {replay_body}"
    );
    assert!(
        replay_body.contains("internal")
            && replay_body.contains("collides")
            && replay_body.contains("mcpstore_tool_route_list"),
        "the replay must name the colliding surface: {replay_body}"
    );
    // The unwound mount must stop serving immediately: nothing of the failed
    // launch remains routable on the reused backend.
    wait_for_catalog_status(
        &format!("http://127.0.0.1:{port}/mcp/good"),
        reqwest::StatusCode::NOT_FOUND,
    )
    .await?;
    // The launch's failure must not own /mcp/good: a normal activation over
    // the same scope works immediately.
    let response = daemon.set_client_activation("good", true).await?;
    assert!(
        response["error"].is_null(),
        "activating good after the failed replay: {response}"
    );
    wait_for_catalog_status(
        &format!("http://127.0.0.1:{port}/mcp/good"),
        reqwest::StatusCode::OK,
    )
    .await?;
    let ensure = reqwest::Client::new()
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=good&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        ensure.status().is_success(),
        "ensure good after the failed replay: {} {}",
        ensure.status(),
        ensure.text().await.unwrap_or_default()
    );
    let mount_url = format!("http://127.0.0.1:{port}/mcp/good");
    let (status, catalog) = fs_catalog(&mount_url, None).await?;
    assert_eq!(status, reqwest::StatusCode::OK, "good catalog must serve");
    assert_eq!(
        catalog["binding"]["client_id"].as_str(),
        Some("good"),
        "the activated client must own the mount: {catalog}"
    );
    let client = connect_http_client(&mount_url).await?;
    assert_eq!(call_greet(&client, "R").await?, "GOOD: Hello, R!");
    client.cancel().await?;
    Ok(())
}

/// A launch whose proxy cannot bind must not keep the backend slot: the
/// candidate dies with its child, and the runtime it displaced — including
/// the hot-added mounts only it holds — comes back. The daemon-retained
/// backend survives bind failure for both the waiting ensure and the
/// accepted-and-returned start, with and without a previous backend.
#[cfg(unix)]
#[tokio::test]
async fn gateway_bind_failure_keeps_the_displaced_backend() -> TestResult {
    run_test_with_timeout(
        "gateway_bind_failure_keeps_the_displaced_backend",
        gateway_bind_failure_keeps_the_displaced_backend_inner(),
    )
    .await
}

#[cfg(unix)]
async fn gateway_bind_failure_keeps_the_displaced_backend_inner() -> TestResult {
    use reqwest::StatusCode;

    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "good-svc",
            "good",
            &[("MCPSTORE_FIXTURE_LABEL", "GOOD".to_string())],
        )),
        "add good-svc",
    );
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "hotfail-svc",
            "hotfail",
            &[("MCPSTORE_FIXTURE_LABEL", "HOTFAIL".to_string())],
        )),
        "add hotfail-svc",
    );
    seed_agent_plugin(&config_path, "good")?;
    seed_agent_plugin(&config_path, "hotfail")?;
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    daemon
        .connect_service("good-svc", "scope=agent&agent_id=good")
        .await?;
    daemon
        .connect_service("hotfail-svc", "scope=agent&agent_id=hotfail")
        .await?;
    let port = reserve_local_port();
    // Held for the whole test: every launch onto it cannot bind.
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("blocker listener");
    let blocked_port = blocker.local_addr().expect("blocker port").port();
    let client = reqwest::Client::new();

    // No backend yet: the failed launch displaces nothing, and the slot ends
    // empty — the next launch starts from a clean slate.
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=good&port={blocked_port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(
        !status.is_success() && body.contains("Failed to bind gateway listener"),
        "ensure onto an occupied port must fail at bind: {status} {body}"
    );
    let status: serde_json::Value = client
        .get(format!("{}/gateway/status", daemon.core_url()))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        status["data"]["running"], false,
        "a failed bind must not run: {status}"
    );
    assert_eq!(status["data"]["boot"]["phase"], "failed", "{status}");

    // Retained backend with a runtime-owned mount only it holds.
    let ensure_store = format!(
        "{}/gateway/ensure?scope=store&port={port}",
        daemon.core_url()
    );
    let response = client.post(&ensure_store).send().await?;
    assert!(
        response.status().is_success(),
        "store launch must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=good&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "hot-adding good must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/good"), StatusCode::OK).await?;
    let response = client
        .post(format!("{}/gateway/stop", daemon.core_url()))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "stopping the proxy must succeed: {}",
        response.status()
    );

    // The bind-failing launch asks for different scopes, so the candidate it
    // builds is fresh — and at the unfixed ordering it is exactly what stays
    // in the slot, losing the retained backend and good's mount with it.
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=hotfail&port={blocked_port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(
        !status.is_success() && body.contains("Failed to bind gateway listener"),
        "ensure onto an occupied port must fail at bind: {status} {body}"
    );
    let response = client.post(&ensure_store).send().await?;
    assert!(
        response.status().is_success(),
        "the original launch must come back after a failed one: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/good"), StatusCode::OK).await?;
    let mount_client = connect_http_client(&format!("http://127.0.0.1:{port}/mcp/good")).await?;
    assert_eq!(call_greet(&mount_client, "R").await?, "GOOD: Hello, R!");
    mount_client.cancel().await?;

    // The same through the accepted-and-returned start: the answer is 200
    // before the bind is even attempted, so poll the status until terminal.
    let response = client
        .post(format!("{}/gateway/stop", daemon.core_url()))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    let response = client
        .post(format!(
            "{}/gateway/start?scope=agent&agent_id=hotfail&port={blocked_port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "start accepts before the child binds: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let status: serde_json::Value = client
            .get(format!("{}/gateway/status", daemon.core_url()))
            .send()
            .await?
            .json()
            .await?;
        if status["data"]["boot"]["phase"] == "failed" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the accepted start never reached a failed terminal: {status}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let response = client.post(&ensure_store).send().await?;
    assert!(
        response.status().is_success(),
        "the original launch must come back after an async failed one: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/good"), StatusCode::OK).await?;
    drop(blocker);
    Ok(())
}

/// A failed multi-scope cold launch must leave nothing behind: the candidate
/// backend it built carries the failed launch's exposure, and keeping it
/// registered makes a later normal activation over the same scopes reconcile
/// against that failed surface and fail over and over.
#[cfg(unix)]
async fn gateway_failed_launch_does_not_poison_later_activations_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "hotfail-svc",
            "hotfail",
            &[
                ("MCPSTORE_FIXTURE_LABEL", "HOTFAIL".to_string()),
                ("MCPSTORE_FIXTURE_ROUTE_TOOL", "1".to_string()),
            ],
        )),
        "add hotfail-svc",
    );
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "good-svc",
            "good",
            &[("MCPSTORE_FIXTURE_LABEL", "GOOD".to_string())],
        )),
        "add good-svc",
    );
    // Both ids exist as ordinary client plugins: the activations below are
    // the panel's normal wire-and-reconcile over these scopes.
    seed_agent_plugin(&config_path, "good")?;
    seed_agent_plugin(&config_path, "hotfail")?;
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    daemon
        .connect_service("hotfail-svc", "scope=agent&agent_id=hotfail")
        .await?;
    daemon
        .connect_service("good-svc", "scope=agent&agent_id=good")
        .await?;
    let port = reserve_local_port();
    // The multi-scope cold launch fails on its colliding scope — and must
    // fail as a whole, leaving no backend registered.
    let start = reqwest::Client::new()
        .post(format!(
            "{}/gateway/start?scope=store&agent_scopes=good,hotfail&expose_tool=true&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        !start.status().is_success(),
        "the colliding launch must fail: {} {}",
        start.status(),
        start.text().await.unwrap_or_default()
    );
    // A normal activation over the same scopes starts from a clean slate.
    for id in ["good", "hotfail"] {
        let response = daemon.set_client_activation(id, true).await?;
        assert!(
            response["error"].is_null(),
            "activating {id} after the failed launch: {response}"
        );
    }
    // The scopes stay launchable afterwards: the retained state did not
    // bend the next launch.
    let ensure = reqwest::Client::new()
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=good&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        ensure.status().is_success(),
        "ensure good after the failed launch: {} {}",
        ensure.status(),
        ensure.text().await.unwrap_or_default()
    );
    let mount_url = format!("http://127.0.0.1:{port}/mcp/good");
    let (status, catalog) = fs_catalog(&mount_url, None).await?;
    assert_eq!(status, reqwest::StatusCode::OK, "good catalog must serve");
    assert_eq!(
        catalog["binding"]["client_id"].as_str(),
        Some("good"),
        "the activated client must own the mount: {catalog}"
    );
    let client = connect_http_client(&mount_url).await?;
    assert_eq!(call_greet(&client, "R").await?, "GOOD: Hello, R!");
    client.cancel().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_ledger_rebuild_takes_over_a_hot_added_scope_path() -> TestResult {
    run_test_with_timeout(
        "gateway_ledger_rebuild_takes_over_a_hot_added_scope_path",
        gateway_ledger_rebuild_takes_over_a_hot_added_scope_path_inner(),
    )
    .await
}

/// Ownership transfer between the runtime and the ledger on one path, hot-add
/// first: a same-exposure ledger record leaves the caller-less mount in place
/// and the wire attempt fails loud without touching the mount or the
/// pre-existing record; a different exposure rebuilds the path as a wired
/// mount and takes the runtime claim with it — a later unwire must then prune
/// the path instead of preserving a stale wired identity forever.
#[cfg(unix)]
async fn gateway_ledger_rebuild_takes_over_a_hot_added_scope_path_inner() -> TestResult {
    use reqwest::StatusCode;
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "claude-svc",
            "claude",
            &[("MCPSTORE_FIXTURE_LABEL", "CLAUDE".to_string())],
        )),
        "add claude-svc",
    );
    // The wire attempt passes activation's plugin gate only because the
    // synthetic plugin is installed and enabled; without it activation fails
    // before the ledger is ever touched.
    seed_agent_plugin(&config_path, "claude")?;
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    // A non-empty ledger arms reconcile pruning.
    daemon.seed_wired_ledger(&["seed-client"])?;
    daemon
        .connect_service("claude-svc", "scope=agent&agent_id=claude")
        .await?;
    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    // Hot-add the agent scope first: a caller-less mount the runtime owns.
    let ensure = reqwest::Client::new()
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=claude",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        ensure.status().is_success(),
        "ensure claude failed: {} {}",
        ensure.status(),
        ensure.text().await.unwrap_or_default()
    );
    let mount_url = |path: &str| format!("http://127.0.0.1:{}/mcp{path}", gateway_child.port);
    let hot_client = connect_http_client(&mount_url("/claude")).await?;
    assert_eq!(call_greet(&hot_client, "A").await?, "CLAUDE: Hello, A!");
    let no_caller = |projection: &serde_json::Value| {
        !projection["data"]["mounts"]
            .as_array()
            .map(|mounts| {
                mounts
                    .iter()
                    .any(|mount| mount["caller"].as_str() == Some("claude"))
            })
            .unwrap_or(false)
    };

    let write_ledger = |entries: serde_json::Value| {
        let ledger = temp_dir.join("gateway-wired.json");
        async move {
            let tmp = ledger.with_extension("json.tmp");
            std::fs::write(&tmp, entries.to_string())?;
            std::fs::rename(&tmp, &ledger)?;
            Ok::<(), Box<dyn std::error::Error>>(())
        }
    };
    let projection = || async {
        reqwest::Client::new()
            .get(format!("{}/gateway/projection", daemon.core_url()))
            .send()
            .await
            .expect("projection request")
            .json::<serde_json::Value>()
            .await
            .expect("projection body")
    };

    // Phase A — default exposure: identical fingerprint, one full reconcile
    // interval must pass without the mount changing hands.
    write_ledger(serde_json::json!({"entries": [
        {"client_id": "seed-client", "applied_at_unix_ms": 0},
        {"client_id": "claude", "applied_at_unix_ms": 0},
    ]}))
    .await?;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(
        no_caller(&projection().await),
        "a same-exposure ledger record must not rebuild the caller-less mount"
    );
    // Wiring that client fails loud (the caller-less mount cannot answer the
    // activation check) without persisting anything: the pre-existing record
    // stays exactly as seeded — never unconditionally unwired, never
    // rewritten with a fresh applied_at — and the mount keeps serving the
    // agent.
    let wire = daemon.set_client_activation("claude", true).await?;
    assert!(
        wire["error"]["code"] == "internal"
            && wire["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("/mcp/claude")),
        "activating over a caller-less mount must fail on the mount reconciliation: {wire}"
    );
    let ledger: serde_json::Value =
        serde_json::from_slice(&std::fs::read(temp_dir.join("gateway-wired.json"))?)?;
    let claude = ledger["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .find(|entry| entry["client_id"] == "claude")
        .expect("the failed wire must persist nothing over the pre-existing record");
    assert_eq!(
        claude["applied_at_unix_ms"], 0,
        "the failed wire must not rewrite the pre-existing record: {claude}"
    );
    assert_eq!(
        call_greet(&hot_client, "PostWire").await?,
        "CLAUDE: Hello, PostWire!"
    );

    // Phase B — different exposure: the record now differs, the next
    // reconciliation rebuilds the path as a wired mount and takes the
    // runtime claim with it.
    write_ledger(serde_json::json!({"entries": [
        {"client_id": "seed-client", "applied_at_unix_ms": 0},
        {"client_id": "claude", "applied_at_unix_ms": 0,
         "expose": {"session_state": false, "tool": true, "prompt": false,
                    "resource": false, "openapi": false, "service": false,
                    "kv": false, "search": false}},
    ]}))
    .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let served = projection().await;
        if !no_caller(&served) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "the divergent ledger record never rebuilt the mount as wired: {served}"
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(
        call_greet(&hot_client, "Wired").await?,
        "CLAUDE: Hello, Wired!"
    );

    // Phase C — unwire: the transferred path must prune, not survive on the
    // stale launch claim.
    let unwire = daemon.set_client_activation("claude", false).await?;
    assert!(
        unwire["error"].is_null(),
        "deactivate after ownership transfer failed: {unwire}"
    );
    wait_for_catalog_status(&mount_url("/claude"), StatusCode::NOT_FOUND).await?;

    hot_client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_failed_rebuild_keeps_the_scope_mount_through_unwire() -> TestResult {
    run_test_with_timeout(
        "gateway_failed_rebuild_keeps_the_scope_mount_through_unwire",
        gateway_failed_rebuild_keeps_the_scope_mount_through_unwire_inner(),
    )
    .await
}

/// A failed rebuild must not hand over ownership: the runtime claim may only
/// be released once the ledger's mount actually serves. Releasing it before
/// the async build loses the path on the next unwire — the ledger revokes
/// its entry, the next reconciliation prunes the still-serving caller-less
/// mount, and the route 404s although its wired replacement never existed.
#[cfg(unix)]
async fn gateway_failed_rebuild_keeps_the_scope_mount_through_unwire_inner() -> TestResult {
    use reqwest::StatusCode;
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    // hotfail's catalog owns a management-tool name, so any wired mount of
    // its scope with the tool family exposed fails to build over the
    // ambiguous surface — the rebuild failure under test. good rebuilds
    // cleanly and acts as the control.
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "hotfail-svc",
            "hotfail",
            &[
                ("MCPSTORE_FIXTURE_LABEL", "HOTFAIL".to_string()),
                ("MCPSTORE_FIXTURE_ROUTE_TOOL", "1".to_string()),
            ],
        )),
        "add hotfail-svc",
    );
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "good-svc",
            "good",
            &[("MCPSTORE_FIXTURE_LABEL", "GOOD".to_string())],
        )),
        "add good-svc",
    );
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    // An existing ledger arms reconcile pruning.
    daemon.seed_wired_ledger(&[])?;
    daemon
        .connect_service("hotfail-svc", "scope=agent&agent_id=hotfail")
        .await?;
    daemon
        .connect_service("good-svc", "scope=agent&agent_id=good")
        .await?;
    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let mount_url = |path: &str| format!("http://127.0.0.1:{}/mcp{path}", gateway_child.port);
    for agent in ["hotfail", "good"] {
        let ensure = reqwest::Client::new()
            .post(format!(
                "{}/gateway/ensure?scope=agent&agent_id={agent}",
                daemon.core_url()
            ))
            .send()
            .await?;
        assert!(
            ensure.status().is_success(),
            "ensure {agent} failed: {} {}",
            ensure.status(),
            ensure.text().await.unwrap_or_default()
        );
    }
    for agent in ["hotfail", "good"] {
        let (status, catalog) = fs_catalog(&mount_url(&format!("/{agent}")), None).await?;
        assert_eq!(status, StatusCode::OK, "{agent} catalog must serve");
        assert!(
            catalog["binding"]["client_id"].is_null(),
            "{agent} mount must be caller-less: {catalog}"
        );
    }

    // The ledger rebuilds both scopes with the tool family exposed: good's
    // build succeeds and changes hands, hotfail's fails on the collision and
    // must keep its caller-less mount plus its runtime claim. `marker` only
    // tells the poll when a reconcile round has landed.
    let exposed = serde_json::json!({
        "session_state": false, "tool": true, "prompt": false,
        "resource": false, "openapi": false, "service": false,
        "kv": false, "search": false,
    });
    let entries = serde_json::json!({"entries": [
        {"client_id": "marker", "applied_at_unix_ms": 0},
        {"client_id": "hotfail", "applied_at_unix_ms": 0, "expose": exposed},
        {"client_id": "good", "applied_at_unix_ms": 0, "expose": exposed},
    ]});
    let ledger = temp_dir.join("gateway-wired.json");
    let tmp = ledger.with_extension("json.tmp");
    std::fs::write(&tmp, entries.to_string())?;
    std::fs::rename(&tmp, &ledger)?;
    let projection = || async {
        reqwest::Client::new()
            .get(format!("{}/gateway/projection", daemon.core_url()))
            .send()
            .await
            .expect("projection request")
            .json::<serde_json::Value>()
            .await
            .expect("projection body")
    };
    let has_caller = |projection: &serde_json::Value, caller: &str| {
        projection["data"]["mounts"]
            .as_array()
            .is_some_and(|mounts| {
                mounts
                    .iter()
                    .any(|mount| mount["caller"].as_str() == Some(caller))
            })
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let served = projection().await;
        if has_caller(&served, "marker") && has_caller(&served, "good") {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("the ledger rebuild never landed: {served}");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // The failed rebuild keeps serving the caller-less mount.
    let (status, catalog) = fs_catalog(&mount_url("/hotfail"), None).await?;
    assert_eq!(status, StatusCode::OK, "hotfail must keep serving");
    assert!(
        catalog["binding"]["client_id"].is_null(),
        "the kept mount must still be caller-less: {catalog}"
    );

    // Unwiring the failed client must leave the still-serving mount alone.
    let response = daemon.set_client_activation("hotfail", false).await?;
    assert!(
        response["error"].is_null(),
        "deactivate hotfail failed: {response}"
    );
    wait_for_catalog_status(&mount_url("/hotfail"), StatusCode::OK).await?;
    // Not just for the instant: later reconciliations keep the claimed mount.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let status = catalog_status(&mount_url("/hotfail")).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "hotfail must survive later reconciliations"
    );

    // Control: the successfully rebuilt client unwires like any wired mount.
    let response = daemon.set_client_activation("good", false).await?;
    assert!(
        response["error"].is_null(),
        "deactivate good failed: {response}"
    );
    wait_for_catalog_status(&mount_url("/good"), StatusCode::NOT_FOUND).await?;

    let _ = gateway_child.shutdown().await;
    Ok(())
}

/// One FS-catalog probe that reads only the status: a pruned mount answers
/// an empty-bodied 404, which would break a JSON-parsing helper.
async fn catalog_status(
    mount_url: &str,
) -> Result<reqwest::StatusCode, Box<dyn std::error::Error>> {
    Ok(reqwest::Client::new()
        .post(format!("{mount_url}/fs-catalog"))
        .header("Accept", "application/json")
        .send()
        .await?
        .status())
}

/// Poll a mount's FS catalog until it answers `expected`. Transport errors
/// (the gateway listens only after `ensure`/`start` return, so early probes
/// get refused under load) are retried like any wrong status: only the
/// expected status ends the poll, the deadline ends the waiting.
async fn wait_for_catalog_status(
    mount_url: &str,
    expected: reqwest::StatusCode,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let status = match catalog_status(mount_url).await {
            Ok(status) => status,
            Err(error) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!("catalog never became reachable: {error}").into());
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        if status == expected {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("catalog still answers {status}, wanted {expected}").into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn call_greet(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let result = client
        .call_tool(
            CallToolRequestParams::new("greet").with_arguments(
                serde_json::json!({"name": name}).as_object().cloned().unwrap(),
            ),
        )
        .await?;
    Ok(result
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.clone())
        .unwrap_or_default())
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

/// One JSON-RPC wire response, for asserting the exact protocol shape the
/// gateway serves to agents.
async fn gateway_call_raw(
    base_url: &str,
    tool_name: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let response = reqwest::Client::new()
        .post(base_url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": tool_name, "arguments": {}},
        }))
        .send()
        .await?;
    Ok(response.json().await?)
}

/// A UUID-shaped instance id anywhere in a failure answer is a leak: the
/// caller never sent one and the vocabulary never needs one. Shape is the
/// canonical 8-4-4-4-12 hex grouping: hyphens at offsets 8/13/18/23, hex
/// everywhere else, and the window must not sit inside a longer hex token.
fn contains_instance_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index + 36 <= bytes.len() {
        let window = &bytes[index..index + 36];
        let embedded = (index > 0 && bytes[index - 1].is_ascii_hexdigit())
            || (index + 36 < bytes.len() && bytes[index + 36].is_ascii_hexdigit());
        if !embedded
            && window
                .iter()
                .enumerate()
                .all(|(position, byte)| match position {
                    8 | 13 | 18 | 23 => *byte == b'-',
                    _ => byte.is_ascii_hexdigit(),
                })
        {
            return true;
        }
        index += 1;
    }
    false
}

#[cfg(test)]
mod uuid_guard_tests {
    use super::contains_instance_uuid;

    /// The exact instance id the M1 mutation face leaked (real daemon UUID
    /// shape) must be caught — this is the regression the first matcher
    /// missed with its wrong 7-3-3-3-15 window.
    #[test]
    fn catches_the_real_leaked_instance_uuid() {
        assert!(contains_instance_uuid(
            "Tool 'greet' not found on this service (a3d58e34-2600-584b-a298-b718e2200a6a)"
        ));
    }

    #[test]
    fn catches_bare_and_dressed_uuids() {
        assert!(contains_instance_uuid("550e8400-e29b-41d4-a716-446655440000"));
        assert!(contains_instance_uuid(
            "prefix 550E8400-E29B-41D4-A716-446655440000 suffix"
        ));
    }

    #[test]
    fn passes_normal_hints_and_names() {
        assert!(!contains_instance_uuid(
            "Tool 'greet' not found on this service"
        ));
        assert!(!contains_instance_uuid(
            "run `mcpstore tools demo` to list this service's tools"
        ));
        assert!(!contains_instance_uuid(""));
    }

    #[test]
    fn rejects_non_uuid_hex_runs_and_near_misses() {
        // 36 hex chars, no hyphens: not the canonical shape.
        assert!(!contains_instance_uuid(&"a".repeat(36)));
        // Hyphens at the wrong offsets (the old matcher's broken window).
        assert!(!contains_instance_uuid(
            "1234567-890-123-456-7890123456789012345"
        ));
        // A UUID embedded in a longer hex token must not match mid-token.
        assert!(!contains_instance_uuid("x550e8400e29b41d4a716446655440000xyz"));
        assert!(!contains_instance_uuid(
            "0550e8400-e29b-41d4-a716-446655440000"
        ));
    }
}

fn assert_unknown_leak_free(
    response: &serde_json::Value,
    sent_name: &str,
    forbidden: &[&str],
    step: &str,
) {
    let error = &response["error"];
    assert_eq!(
        error["code"].as_i64(),
        Some(-32602),
        "{step}: an unknown name must be a protocol invalid_params error, got {response}"
    );
    let message = error["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with(&format!("Unknown tool: {sent_name}")),
        "{step}: unknown-name answer must name only what the caller sent, got: {message}"
    );
    let wire = serde_json::to_string(response).expect("serialize unknown-tool response");
    for token in forbidden {
        assert!(
            !wire.contains(token),
            "{step}: unknown-name answer leaked hidden-surface token {token}: {wire}"
        );
    }
    assert!(
        !contains_instance_uuid(&wire),
        "{step}: unknown-name answer leaked an instance id: {wire}"
    );
}

#[tokio::test]
async fn call_failure_reasons_are_distinguishable_and_consistent_across_entries() -> TestResult {
    run_test_with_timeout(
        "call_failure_reasons_are_distinguishable_and_consistent_across_entries",
        call_failure_reasons_inner(),
    )
    .await
}

async fn call_failure_reasons_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let pythonpath = format!(
        "{}:{}",
        repo_root().join("satellite/python").display(),
        repo_root().join("satellite/cli/tests/fixtures").display()
    );
    let mock = fixture_script();
    let exe_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/execution_mcp_server.py")
        .canonicalize()
        .expect("execution fixture path");
    let die_flag = temp_dir.join("dead-die-flag");

    let add = |name: &str, scope_args: &[String], extra_env: &[(&str, String)]| {
        let mut args = vec![
            "add".to_string(),
            name.to_string(),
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
        args.extend_from_slice(scope_args);
        args.push("--".to_string());
        args.push("python3".to_string());
        args.push(
            if name == "demo" {
                mock.display().to_string()
            } else {
                exe_fixture.display().to_string()
            },
        );
        assert_success(&run_cli(&args), &format!("add {name}"));
    };
    let store_scope: [String; 0] = [];
    add("demo", &store_scope, &[]);
    add(
        "slowpoke",
        &store_scope,
        &[(
            "MCP_EXECUTION_TOOLS",
            "slow,noop".to_string(),
        )],
    );
    add(
        "deadsvc",
        &store_scope,
        &[("MCP_EXECUTION_TOOLS", "fixture_ping".to_string()), ("MCP_EXECUTION_DIE_FILE", die_flag.display().to_string())],
    );
    add(
        "agentsvc",
        &[
            "--scope".to_string(),
            "agent".to_string(),
            "--agent".to_string(),
            "claude".to_string(),
        ],
        &[("MCP_EXECUTION_TOOLS", "fixture_agent".to_string())],
    );

    let daemon = TestDaemon::start(&[
        "--config-path".to_string(),
        config_path.display().to_string(),
    ])
    .await?;
    for service in ["demo", "slowpoke", "deadsvc"] {
        daemon
            .connect_service(service, "scope=store")
            .await
            .map_err(|error| format!("connect {service} failed: {error}"))?;
    }
    daemon
        .connect_service("agentsvc", "scope=agent&agent_id=claude")
        .await
        .map_err(|error| format!("connect agentsvc failed: {error}"))?;

    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let base_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let client = match connect_http_client(&base_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "gateway handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    // The mount serves every connected store service's tools under bare,
    // collision-free names — the visible surface this ticket reasons about.
    let mut tool_names = client
        .list_all_tools()
        .await?
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    tool_names.sort();
    assert_eq!(
        tool_names,
        vec![
            "fixture_ping".to_string(),
            "greet".to_string(),
            "noop".to_string(),
            "slow".to_string()
        ],
        "store mount must expose exactly the store-bound tools; agent-only fixture_agent stays hidden"
    );

    // ===== Healthy positive controls =====
    let hello = client
        .call_tool(
            CallToolRequestParams::new("greet")
                .with_arguments(call_args(serde_json::json!({"name": "RR08"}))),
        )
        .await?;
    assert_eq!(
        hello.content.first().and_then(ContentBlock::as_text).map(|text| text.text.as_str()),
        Some("Hello, RR08!")
    );
    let ping = client.call_tool(CallToolRequestParams::new("fixture_ping")).await?;
    assert_eq!(
        ping.content.first().and_then(ContentBlock::as_text).map(|text| text.text.as_str()),
        Some("fixture-ping")
    );

    // ===== CLI entry (daemon mode = the kernel/SDK surface): healthy =====
    let run_daemon_cli = |args: &[&str]| {
        Command::new(cli_bin())
            .args(args)
            .current_dir(repo_root())
            .env(
                "MCPSTORE_SOCKET",
                format!(
                    "/tmp/mcpstore-gw-{}-{}.sock",
                    std::process::id(),
                    daemon.core.port()
                ),
            )
            .env(
                "MCPSTORE_PID",
                temp_dir.join("kernel.pid"),
            )
            .env("HOME", temp_dir.join("home"))
            .output()
            .expect("failed to run mcpstore cli on daemon")
    };
    let healthy = run_daemon_cli(&["call", "demo", "greet", "name:CLI"]);
    let healthy_stdout = assert_success(&healthy, "cli call demo greet");
    assert!(
        healthy_stdout.contains("Hello, CLI!"),
        "cli healthy call must reach the fixture: {healthy_stdout}"
    );

    // ===== Panel entry: healthy =====
    let panel_call = |core: String, url_tail: String, body: serde_json::Value| async move {
        reqwest::Client::new()
            .post(format!("{core}{url_tail}"))
            .json(&body)
            .send()
            .await
    };
    let panel_healthy = panel_call(
        daemon.core_url(),
        "/services/demo/tools/call".to_string(),
        serde_json::json!({"tool_name": "greet", "args": {"name": "Panel"}}),
    )
    .await
    .map_err(|error| format!("panel healthy call request failed: {error}"))?;
    assert!(
        panel_healthy.status().is_success(),
        "panel healthy call failed: {}",
        panel_healthy.text().await.unwrap_or_default()
    );

    // ===== Unknown tool on a known, healthy service =====
    // CLI: the store answers with its failure-code vocabulary; the human
    // render must carry the code AND the actionable hint.
    let cli_unknown_tool = run_daemon_cli(&["call", "demo", "never_existed"]);
    assert!(
        !cli_unknown_tool.status.success(),
        "cli unknown tool must fail, got success"
    );
    let cli_unknown_stderr = String::from_utf8_lossy(&cli_unknown_tool.stderr).to_string();
    eprintln!("[probe] cli unknown tool: {cli_unknown_stderr}");
    assert!(
        cli_unknown_stderr.contains("hint:"),
        "cli unknown-tool failure must print the actionable hint: {cli_unknown_stderr}"
    );
    assert!(
        cli_unknown_stderr.contains("route_not_found") || cli_unknown_stderr.contains("tool_not_available"),
        "cli unknown tool must answer with a name-vocabulary code, got: {cli_unknown_stderr}"
    );
    // Panel: same failure, same code, now with retryable + hint parity.
    let panel_unknown_tool = panel_call(
        daemon.core_url(),
        "/services/demo/tools/call".to_string(),
        serde_json::json!({"tool_name": "never_existed"}),
    )
    .await
    .map_err(|error| format!("panel unknown-tool call failed: {error}"))?;
    assert_eq!(
        panel_unknown_tool.status().as_u16(),
        404,
        "panel unknown tool must 404"
    );
    let panel_unknown = panel_unknown_tool.json::<serde_json::Value>().await?;
    let panel_unknown_code = panel_unknown["errors"][0]["code"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        panel_unknown_code == "route_not_found" || panel_unknown_code == "tool_not_available",
        "panel unknown tool must answer with a name-vocabulary code, got: {panel_unknown}"
    );
    assert!(
        panel_unknown["errors"][0]["retryable"].is_boolean(),
        "panel unknown-tool envelope must carry retryable like every other entry: {panel_unknown}"
    );
    assert!(
        panel_unknown["errors"][0]["hint"].is_string(),
        "panel unknown-tool envelope must carry the actionable hint: {panel_unknown}"
    );

    // ===== Unknown service at both operator entries =====
    let cli_unknown_service = run_daemon_cli(&["call", "ghostsvc", "greet"]);
    assert!(!cli_unknown_service.status.success());
    let cli_unknown_service_stderr = String::from_utf8_lossy(&cli_unknown_service.stderr).to_string();
    eprintln!("[probe] cli unknown service: {cli_unknown_service_stderr}");
    assert!(cli_unknown_service_stderr.contains("service_not_found"));
    assert!(cli_unknown_service_stderr.contains("hint:"));
    let panel_unknown_service = panel_call(
        daemon.core_url(),
        "/tools/call".to_string(),
        serde_json::json!({"service_name": "ghostsvc", "tool_name": "greet"}),
    )
    .await
    .map_err(|error| format!("panel unknown-service call failed: {error}"))?;
    assert_eq!(panel_unknown_service.status().as_u16(), 404);
    let panel_unknown_service = panel_unknown_service.json::<serde_json::Value>().await?;
    eprintln!("[probe] panel unknown service: {panel_unknown_service}");
    assert_eq!(
        panel_unknown_service["errors"][0]["code"].as_str(),
        Some("service_not_found"),
        "panel and cli must name the same failure code for an unknown service"
    );
    assert_eq!(
        panel_unknown_service["errors"][0]["retryable"].as_bool(),
        Some(false),
        "unknown service is a naming mistake, not a transient state"
    );
    assert!(panel_unknown_service["errors"][0]["hint"].is_string());

    // ===== Removed old name + other-scope-only name + never-existed name:
    // identical unknown answers, zero hidden-surface leakage =====
    let unbind = reqwest::Client::new()
        .delete(format!(
            "{}/services/demo/scopes/store",
            daemon.core_url()
        ))
        .send()
        .await
        .map_err(|error| format!("unbind demo failed: {error}"))?;
    assert!(
        unbind.status().is_success(),
        "unbind demo rejected: {}",
        unbind.text().await.unwrap_or_default()
    );
    let forbidden = [
        "slowpoke",
        "deadsvc",
        "agentsvc",
        "claude",
        "demo",
    ];
    let mut unknown_hints = Vec::new();
    for (sent_name, step) in [
        ("never_existed", "never-existed name"),
        ("greet", "removed old name (unbind demo)"),
        ("fixture_agent", "other-scope-only name"),
    ] {
        let response = gateway_call_raw(&base_url, sent_name).await?;
        assert_unknown_leak_free(&response, sent_name, &forbidden, step);
        let hint = response["error"]["data"]["hint"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            hint.contains("tools/list"),
            "{step}: unknown-name hint must offer the same escape hatch, got: {hint}"
        );
        unknown_hints.push(hint);
    }
    assert_eq!(
        unknown_hints[0], unknown_hints[1],
        "never-existed and removed-old names must share one hint"
    );
    assert_eq!(
        unknown_hints[1], unknown_hints[2],
        "removed-old and other-scope-only names must share one hint"
    );

    // ===== Execution timeout at the gateway: distinguishable from unknown
    // (isError result, not protocol error) and from transient-unavailable
    // (retryable=true, "may still be running") =====
    let timed_out = client
        .call_tool(CallToolRequestParams::new("slow"))
        .await
        .map_err(|error| format!("slow call itself errored: {error}"))?;
    assert_eq!(timed_out.is_error, Some(true), "slow call must answer an error result");
    let timeout_text = timed_out
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.clone())
        .unwrap_or_default();
    let timeout_envelope: serde_json::Value = serde_json::from_str(&timeout_text)
        .map_err(|error| format!("timeout envelope unreadable: {error}; text: {timeout_text}"))?;
    eprintln!("[probe] gateway timeout envelope: {timeout_envelope}");
    assert_eq!(
        timeout_envelope["code"].as_str(),
        Some("call_timed_out"),
        "gateway budget expiry must answer call_timed_out"
    );
    // Deliberate verdict: a timed-out call may still be running upstream, so
    // retrying is the user's decision — retryable stays false while the hint
    // still tells the agent what a retry would mean. This is exactly what
    // distinguishes a timeout from transient unavailability, where the call
    // never reached upstream and retrying is safe (retryable=true below).
    assert_eq!(
        timeout_envelope["retryable"].as_bool(),
        Some(false),
        "timeout verdict must stay non-retryable: the call may have executed"
    );
    assert!(
        timeout_envelope["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("retry"),
        "timeout hint must offer retry guidance: {timeout_envelope}"
    );

    // CLI timeout with an explicit budget: same code, same hint, fast.
    let cli_timeout = run_daemon_cli(&[
        "call",
        "slowpoke",
        "slow",
        "--max-total-timeout",
        "2",
    ]);
    assert!(!cli_timeout.status.success(), "cli slow call must fail");
    let cli_timeout_stderr = String::from_utf8_lossy(&cli_timeout.stderr).to_string();
    eprintln!("[probe] cli timeout: {cli_timeout_stderr}");
    assert!(cli_timeout_stderr.contains("call_timed_out"));
    assert!(cli_timeout_stderr.contains("hint:"));

    // ===== Transient unavailability: connected once, then the upstream
    // process refuses to come back. Gateway, CLI and panel must all answer
    // with a connection-family code — never "Unknown tool", never a timeout.
    std::fs::write(&die_flag, b"die").map_err(|error| format!("touch die flag: {error}"))?;
    let disconnect = reqwest::Client::new()
        .post(format!(
            "{}/services/deadsvc/disconnect?scope=store",
            daemon.core_url()
        ))
        .send()
        .await
        .map_err(|error| format!("disconnect deadsvc failed: {error}"))?;
    assert!(
        disconnect.status().is_success(),
        "disconnect deadsvc rejected: {}",
        disconnect.text().await.unwrap_or_default()
    );

    let transient = client
        .call_tool(CallToolRequestParams::new("fixture_ping"))
        .await
        .map_err(|error| format!("transient call protocol-errored: {error}"))?;
    assert_eq!(
        transient.is_error,
        Some(true),
        "transient call must be an error result, not a protocol error"
    );
    let transient_text = transient
        .content
        .first()
        .and_then(ContentBlock::as_text)
        .map(|text| text.text.clone())
        .unwrap_or_default();
    let transient_envelope: serde_json::Value = serde_json::from_str(&transient_text)
        .map_err(|error| format!("transient envelope unreadable: {error}; text: {transient_text}"))?;
    eprintln!("[probe] gateway transient envelope: {transient_envelope}");
    let transient_code = transient_envelope["code"].as_str().unwrap_or_default().to_string();
    const CONNECTION_FAMILY: [&str; 9] = [
        "not_connected",
        "connection_spawn_failed",
        "connection_refused",
        "connection_timed_out",
        "connection_closed",
        "handshake_failed",
        "handshake_rejected",
        "handshake_uncorrelated",
        "service_unavailable",
    ];
    assert!(
        CONNECTION_FAMILY.contains(&transient_code.as_str()),
        "transient answer must be a connection-family code, got: {transient_code} ({transient_envelope})"
    );
    assert_ne!(
        transient_code, "call_timed_out",
        "transient unavailability must not masquerade as a timeout"
    );
    assert!(
        transient_envelope["hint"].is_string(),
        "transient envelope must carry the actionable hint: {transient_envelope}"
    );

    let cli_transient = run_daemon_cli(&["call", "deadsvc", "fixture_ping"]);
    assert!(!cli_transient.status.success());
    let cli_transient_stderr = String::from_utf8_lossy(&cli_transient.stderr).to_string();
    eprintln!("[probe] cli transient: {cli_transient_stderr}");
    assert!(
        CONNECTION_FAMILY.iter().any(|code| cli_transient_stderr.contains(code)),
        "cli transient answer must be a connection-family code: {cli_transient_stderr}"
    );
    assert!(cli_transient_stderr.contains("hint:"));

    let panel_transient_response = panel_call(
        daemon.core_url(),
        "/services/deadsvc/tools/call".to_string(),
        serde_json::json!({"tool_name": "fixture_ping"}),
    )
    .await
    .map_err(|error| format!("panel transient call failed: {error}"))?;
    let panel_transient_status = panel_transient_response.status().as_u16();
    let panel_transient = panel_transient_response.json::<serde_json::Value>().await?;
    eprintln!("[probe] panel transient: {panel_transient}");
    assert_eq!(
        panel_transient["errors"][0]["code"].as_str(),
        Some(transient_code.as_str()),
        "panel and gateway must name the same failure code for the same transient failure"
    );
    assert!(
        matches!(panel_transient_status, 502 | 503 | 504),
        "panel transient must map into the upstream-unavailable status band, got {panel_transient_status}"
    );
    assert_eq!(
        panel_transient["errors"][0]["retryable"].as_bool(),
        Some(true),
        "transient failure must advertise retryable on the panel surface: {panel_transient}"
    );
    assert!(
        panel_transient["errors"][0]["hint"].is_string(),
        "transient failure must carry the hint on the panel surface: {panel_transient}"
    );

    client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

/// One isolated daemon per test. Gateway children are owned by this daemon;
/// dropping the fixture stops its gateways and kills only that daemon, never
/// the user's real one.
/// Seed a synthetic client plugin into the daemon's future user dir, before
/// `TestDaemon::start` (which enables every seeded plugin): the activation
/// gate requires an enabled `plugin.toml`, and real plugin discovery depends
/// on whatever clients the host machine happens to have installed.
fn seed_agent_plugin(config_path: &Path, id: &str) -> std::io::Result<()> {
    let plugin_dir = config_path
        .parent()
        .expect("config path parent")
        .join("home/.mcpstore/plugins")
        .join(id);
    std::fs::create_dir_all(&plugin_dir)?;
    std::fs::write(
        plugin_dir.join("plugin.toml"),
        format!(
            r#"[plugin]
id = "{id}"
label = "{id}"
spec_version = 4
plugin_version = "1.0.0"
description = "Synthetic test client plugin."

[[documents]]
id = "user"
format = "json"
candidates = ["~/{id}.json"]

  [[documents.locators]]
  id = "user"
  table = ["mcpServers"]
  scope = "user"
  create_file = true
  create_container = true
  import_profile = "default"
  gateway_profile = "default"

[import_profiles.default]
supported_fields = ["command", "args", "env", "url", "headers"]

[gateway_profiles.default]
url_key = "url"
extra = {{ type = "http" }}

[discover]
config_paths = ["~/{id}.json"]
config_dirs = ["~/.{id}"]
"#
        ),
    )
}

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
        &["--agent-scopes".to_string(), "agent-d".to_string()],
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
    child: tokio::process::Child,
    /// Where the daemon's HTTP API listens.
    core: std::net::SocketAddr,
    /// Directory holding the daemon's mcp.json / config.toml / gateway ledger.
    data_dir: PathBuf,
    /// The daemon's admin kernel socket (ClientActivate/Deactivate channel).
    #[cfg(unix)]
    socket: PathBuf,
    /// The gateway port written into the daemon's HOME app config: launches
    /// that omit `?port=` (the panel's own mcpfs management actions) resolve
    /// to it.
    gateway_port: u16,
    /// The pid file `start` pointed the daemon at.
    pid_path: PathBuf,
    /// The daemon's HOME directory.
    home: PathBuf,
}

impl TestDaemon {
    /// The base URL of the daemon's HTTP API.
    fn core_url(&self) -> String {
        format!("http://{}", self.core)
    }

    /// Activate or deactivate a wired client through the daemon's kernel
    /// socket — the channel the panel drives. The ledger write plus the
    /// gateway mount reconciliation happen before the response returns.
    #[cfg(unix)]
    async fn set_client_activation(
        &self,
        client_id: &str,
        active: bool,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        kernel_request(
            &self.socket,
            1,
            if active {
                "ClientActivate"
            } else {
                "ClientDeactivate"
            },
            serde_json::json!({ "id": client_id }),
            30_000,
        )
        .await
    }

    /// Seed the gateway wired ledger with activated clients. Production
    /// runs reconcile actively once the ledger exists; a missing ledger file
    /// keeps every mount unchanged and would hide prune regressions.
    fn seed_wired_ledger(&self, client_ids: &[&str]) -> std::io::Result<()> {
        let ledger = self.data_dir.join("gateway-wired.json");
        std::fs::write(
            &ledger,
            serde_json::json!({
                "entries": client_ids
                    .iter()
                    .map(|client_id| {
                        serde_json::json!({
                            "client_id": client_id,
                            "applied_at_unix_ms": 0,
                        })
                    })
                    .collect::<Vec<_>>(),
            })
            .to_string(),
        )
    }

    /// The daemon's kernel socket, named as `start` wrote it (test-process
    /// pid + core port, matching the daemon's own convention).
    fn socket_path(&self) -> String {
        format!(
            "/tmp/mcpstore-gw-{}-{}.sock",
            std::process::id(),
            self.core.port()
        )
    }

    /// The pid file `start` pointed the daemon at. It lives beside the test's
    /// config file, so it stays valid as long as the daemon does.
    fn pid_path(&self, config_path: &Path) -> PathBuf {
        config_path
            .parent()
            .expect("config path has a parent")
            .join("kernel.pid")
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
        // Enable every plugin seeded into the user dir: the activation gate
        // checks the plugin registry, whose enabled list lives in the
        // HOME-side app config — real discovery would depend on the host's
        // own installed clients.
        let enabled: Vec<String> = std::fs::read_dir(home.join(".mcpstore/plugins"))
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().join("plugin.toml").is_file())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        if !enabled.is_empty() {
            let app_config = home.join(".mcpstore/config.toml");
            std::fs::write(
                &app_config,
                format!(
                    "[plugins]\nenabled = [{}]\n",
                    enabled
                        .iter()
                        .map(|id| format!("\"{id}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )?;
        }
        // Every daemon carries its own reserved gateway port: a launch that
        // omits `?port=` — the panel's mcpfs management actions do — must
        // resolve to a port no sibling test daemon can also claim.
        let gateway_port = reserve_local_port();
        std::fs::write(
            dir.join("config.toml"),
            format!(
                "[server]\nhost = \"127.0.0.1\"\nport = {}\ncore_enabled = true\nweb_enabled = false\nrpc_port = 0\n{extra_app_config}\n[gateway]\nhost = \"127.0.0.1\"\nport = {gateway_port}\n",
                core.port()
            ),
        )?;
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
                    data_dir: dir.to_path_buf(),
                    #[cfg(unix)]
                    socket: socket.clone(),
                    gateway_port,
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
        let mut command = Command::new(cli_bin());
        command
            .args(args)
            .current_dir(repo_root())
            .env("MCPSTORE_PID", &self.pid_path)
            .env("HOME", &self.home);
        #[cfg(unix)]
        command.env("MCPSTORE_SOCKET", &self.socket);
        command
            .output()
            .expect("failed to run mcpstore cli against the daemon")
    }

    /// Kernel-face discovery env for sibling CLI processes: the Unix socket
    /// on unix; on Windows the PID file the endpoint-file discovery rides on.
    fn cli_kernel_env(&self) -> Vec<(String, PathBuf)> {
        let mut env = vec![("MCPSTORE_PID".to_string(), self.data_dir.join("kernel.pid"))];
        #[cfg(unix)]
        env.push(("MCPSTORE_SOCKET".to_string(), self.socket.clone()));
        env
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
            // `--agent X` launches an agent-scoped gateway (`agent_id`); for
            // a store-scope launch with extra dedicated mounts pass
            // `--agent-scopes a,b` (comma-separated, same as production).
            "--agent" => "agent_id",
            "--agent-scopes" => "agent_scopes",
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

/// One request over the daemon's admin kernel socket (newline-delimited
/// JSON, protocol 1, default namespace), the way the panel drives it. The
/// deadline is the caller's: the daemon drops the operation at its own
/// deadline and answers a timeout error, so tests can exercise cancellation
/// inside long-running operations.
#[cfg(unix)]
async fn kernel_request(
    socket: &std::path::Path,
    request_id: u64,
    operation: &str,
    payload: serde_json::Value,
    deadline_ms: u64,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    use tokio::io::AsyncBufReadExt;
    let stream = tokio::net::UnixStream::connect(socket).await?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(reader);
    kernel_write_line(
        &mut writer,
        &serde_json::json!({
            "protocol_version": 1,
            "namespace": "mcpstore",
            "client_capabilities": [],
        }),
    )
    .await?;
    let mut handshake_line = String::new();
    reader.read_line(&mut handshake_line).await?;
    let accepted: serde_json::Value = serde_json::from_str(handshake_line.trim())?;
    if !accepted["error"].is_null() {
        return Err(format!("kernel handshake rejected: {accepted}").into());
    }
    kernel_write_line(
        &mut writer,
        &serde_json::json!({
            "request_id": request_id,
            "operation": operation,
            "payload": payload,
            "deadline_ms": deadline_ms,
        }),
    )
    .await?;
    let mut response_line = String::new();
    reader.read_line(&mut response_line).await?;
    Ok(serde_json::from_str(response_line.trim())?)
}

#[cfg(unix)]
async fn kernel_write_line(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    value: &serde_json::Value,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut line = serde_json::to_string(value).expect("kernel line");
    line.push('\n');
    writer.write_all(line.as_bytes()).await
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
/// dead member is named in `degraded` per category (service, kind), absent
/// from `services` and its entries are gone. A mount narrowed to one instance describes nothing, and runs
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
    // Degraded entries are (service, category) pairs: the dead member
    // degrades each catalog category it would have contributed to.
    assert_eq!(
        catalog["degraded"],
        serde_json::json!([
            ["dead", "prompt"],
            ["dead", "resource"],
            ["dead", "resource template"],
        ])
    );
    // The degraded member stays in `services` (degradation only strips its
    // entries), but it contributes nothing to the directory itself.
    assert!(
        catalog["items"]
            .as_array()
            .expect("items array")
            .iter()
            .all(|item| !item["display_services"]
                .as_array()
                .expect("display_services")
                .iter()
                .any(|service| service == "dead")),
        "a degraded service contributes no entries: {catalog}"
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

/// Published files keep obeying their mount across lifecycle changes: a
/// transient disconnect, a refresh that cannot reach the mount, an unbind,
/// and a mount re-pointed at another scope each leave the directory untouched
/// and route every call through the bound mount — never to a same-named
/// instance in another scope, counted by the fixtures' own call logs.
#[cfg(unix)]
#[tokio::test]
async fn fs_executions_obey_the_mount_across_lifecycle_changes() -> TestResult {
    run_test_with_timeout(
        "fs_executions_obey_the_mount_across_lifecycle_changes",
        fs_executions_obey_the_mount_across_lifecycle_changes_inner(),
    )
    .await
}

#[cfg(unix)]
async fn fs_executions_obey_the_mount_across_lifecycle_changes_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let store_log = temp_dir.join("store-calls.log");
    let research_log = temp_dir.join("research-calls.log");
    let die_flag = temp_dir.join("store-die-flag");
    let template = ("MCPSTORE_FIXTURE_TEMPLATE", "1".to_string());
    for (args, step) in [
        (
            fixture_add_args(
                &config_path,
                "demo",
                &[
                    template.clone(),
                    ("MCPSTORE_FIXTURE_CALL_LOG", store_log.display().to_string()),
                    ("MCPSTORE_FIXTURE_FS", "1".to_string()),
                    (
                        "MCPSTORE_FIXTURE_DIE_FILE",
                        die_flag.display().to_string(),
                    ),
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
                    (
                        "MCPSTORE_FIXTURE_CALL_LOG",
                        research_log.display().to_string(),
                    ),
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
    let root = temp_dir.join("lifecycle-fs");
    let text_of = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let publish_output = run_fs(
        &home,
        &fs_publish_args(&mount, "store", None, &root, None),
        &[],
    );
    assert_success(&publish_output, "publish the store scope");

    // What the two instances were asked, in order: the actual instance count
    // behind every verdict below.
    let asked = |log: &Path| -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let entry = root.join("tools/greet");
    let run = |entry: &Path, args: &[&str]| -> Output {
        Command::new(entry)
            .args(args)
            .current_dir(&temp_dir)
            .env("HOME", &home)
            .output()
            .unwrap_or_else(|cause| panic!("failed to run {}: {cause}", entry.display()))
    };
    // Byte-for-byte disk state: no lifecycle change may delete or modify the
    // published directory behind the user's back.
    let disk = || -> Vec<(String, Vec<u8>)> {
        files_under(&root)
            .into_iter()
            .map(|path| {
                (
                    path.clone(),
                    std::fs::read(root.join(&path)).expect("a published file"),
                )
            })
            .collect()
    };
    let baseline = disk();

    // ===== Healthy: one call reaches the store instance, never research. ==
    let ran = |args: &[&str], log_len_before: usize| {
        let output = run(&entry, args);
        assert!(
            output.status.success() && text_of(&output.stdout) == "Hello, Ann!",
            "{args:?}: status={}\nstdout=\n{}\nstderr=\n{}",
            output.status,
            text_of(&output.stdout),
            text_of(&output.stderr)
        );
        let store = asked(&store_log);
        assert_eq!(
            store.iter().filter(|call| call.as_str() == "tool:greet").count(),
            log_len_before + 1,
            "{args:?}: the store instance must answer exactly one more call"
        );
    };
    ran(&["--name=Ann"], 0);
    assert!(
        asked(&research_log).is_empty(),
        "the research instance must never be asked by a store directory"
    );
    assert_eq!(disk(), baseline, "a healthy call must not touch the disk");

    // ===== Transient disconnect: the directory stays, the call still goes to
    // its own mount (no direct service line, no research answer), and the
    // same entry works again once the service is back. A respawning upstream
    // would make the call transparently reconnect (the mount is still bound
    // and the same instance answers), so the probe pins the outage: the
    // fixture refuses to come back (die file), and the disconnect stays a
    // real outage. =====
    let disconnect = reqwest::Client::new()
        .post(format!(
            "{}/services/demo/disconnect?scope=store",
            daemon.core_url()
        ))
        .send()
        .await
        .map_err(|error| format!("disconnect failed: {error}"))?;
    assert!(
        disconnect.status().is_success(),
        "disconnect rejected: {}",
        disconnect.text().await.unwrap_or_default()
    );
    std::fs::write(&die_flag, b"die").map_err(|error| format!("touch die flag: {error}"))?;
    let store_calls_after_disconnect = asked(&store_log).len();
    let disconnected = run(&entry, &["--name=Ann"]);
    assert!(
        !disconnected.status.success(),
        "a disconnected mount must not answer success: {}",
        text_of(&disconnected.stdout)
    );
    let disconnected_error = text_of(&disconnected.stderr);
    // The mount refuses out of its own surface: either the live catalog has
    // already dropped the tool (unknown-tool answer) or the call raced the
    // invalidation and the funnel answered the failed reconnect (transient
    // envelope). Both say "not available right now" from the bound mount;
    // neither is a success, a direct service line or another scope's answer.
    let combined = format!("{}{disconnected_error}", text_of(&disconnected.stdout));
    let transient_envelope = serde_json::from_str::<serde_json::Value>(
        text_of(&disconnected.stdout).trim(),
    )
    .ok()
    .and_then(|result| {
        result["content"][0]["text"]
            .as_str()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
    })
    .map(|envelope| {
        matches!(
            envelope["code"].as_str().unwrap_or_default(),
            "not_connected"
                | "connection_spawn_failed"
                | "connection_refused"
                | "connection_timed_out"
                | "connection_closed"
                | "handshake_failed"
                | "handshake_rejected"
                | "handshake_uncorrelated"
                | "service_unavailable"
        )
    })
    .unwrap_or(false);
    assert!(
        combined.contains("Unknown tool") || transient_envelope,
        "the disconnected entry must refuse with the mount's own answer (unknown-tool or \
         transient envelope), got: {combined}"
    );
    eprintln!("[probe] invoke during disconnect: {combined}");
    assert_eq!(
        asked(&store_log).len(),
        store_calls_after_disconnect,
        "the failed call must not reach the service behind the gateway"
    );
    assert!(
        asked(&research_log).is_empty(),
        "the disconnected call must never fall through to the research instance"
    );
    assert_eq!(disk(), baseline, "a transient disconnect must not touch the disk");
    std::fs::remove_file(&die_flag).map_err(|error| format!("clear die flag: {error}"))?;
    daemon.connect_service("demo", "scope=store").await?;
    ran(&["--name=Ann"], asked(&store_log).len() - 1);
    assert_eq!(disk(), baseline, "a reconnect must not touch the disk");

    // ===== Refresh that cannot reach the mount: the complete old generation
    // stays on disk, generation unchanged; recovery switches exactly once to
    // the complete new generation, with no mixed files and no research
    // content attributed to the store directory. =====
    let _ = gateway_child.shutdown().await;
    let refresh = || {
        run_fs(
            &home,
            &[
                "refresh".to_string(),
                "--root".to_string(),
                root.display().to_string(),
            ],
            &[],
        )
    };
    let failed_refresh = refresh();
    assert!(
        !failed_refresh.status.success(),
        "refresh without the mount must fail: {}",
        text_of(&failed_refresh.stdout)
    );
    eprintln!(
        "[probe] refresh failure: {}",
        text_of(&failed_refresh.stderr)
    );
    assert_eq!(disk(), baseline, "a failed refresh must not touch the disk");
    let manifest: serde_json::Value = serde_json::from_str(&published_text(
        &root,
        ".mcpstore/fs.json",
    ))?;
    assert_eq!(manifest["generation"], 1, "the old generation must stay");

    let recovered_child = spawn_gateway_on(&daemon, port, &[]).await?;
    let refreshed = refresh();
    assert_success(&refreshed, "refresh after recovery");
    assert!(
        text_of(&refreshed.stdout).contains("generation 2"),
        "{}",
        text_of(&refreshed.stdout)
    );
    // The switch is complete: same tree shape, every entry byte-identical,
    // and only the manifest carries the new generation.
    assert_eq!(
        files_under(&root),
        baseline.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(),
        "the recovered generation must have the same tree shape"
    );
    for (path, bytes) in &baseline {
        if path == ".mcpstore/fs.json" {
            continue;
        }
        assert_eq!(
            std::fs::read(root.join(path)).expect("a recovered entry"),
            *bytes,
            "{path}: the recovered generation must carry the same bytes"
        );
    }
    let refreshed_manifest: serde_json::Value =
        serde_json::from_str(&published_text(&root, ".mcpstore/fs.json"))?;
    assert_eq!(refreshed_manifest["generation"], 2);
    // From here the disk baseline is the recovered generation: the lifecycle
    // changes below may not move it either.
    let baseline = disk();
    for path in files_under(&root) {
        if path.ends_with(".json") && path.contains("prompts") {
            let bytes = std::fs::read(root.join(&path))?;
            assert!(
                !bytes.windows("research:".len()).any(|w| w == b"research:"),
                "{path}: store directory must not carry research-attributed content"
            );
        }
    }
    assert!(
        asked(&research_log).is_empty(),
        "a store refresh must not read the research instance"
    );

    // ===== Unbind: the old script's tool is gone from the mount, the script
    // refuses, and neither instance is called — the same-named research
    // instance least of all. =====
    let unbind = reqwest::Client::new()
        .delete(format!(
            "{}/services/demo/scopes/store",
            daemon.core_url()
        ))
        .send()
        .await
        .map_err(|error| format!("unbind failed: {error}"))?;
    assert!(
        unbind.status().is_success(),
        "unbind rejected: {}",
        unbind.text().await.unwrap_or_default()
    );
    let store_calls_after_unbind = asked(&store_log).len();
    // The mount must drop the name itself (unknown-tool answer), not launder
    // the unbind into a store-level failure: poll past the event race.
    let mut unbound_error = String::new();
    for _ in 0..50 {
        let unbound = run(&entry, &["--name=Ann"]);
        unbound_error = format!(
            "{}{}",
            text_of(&unbound.stdout),
            text_of(&unbound.stderr)
        );
        if unbound_error.contains("Unknown tool: greet") {
            break;
        }
        assert!(
            !unbound.status.success(),
            "an unbound tool must refuse, got: {}",
            text_of(&unbound.stdout)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        unbound_error.contains("Unknown tool: greet"),
        "after unbind the mount itself must not know the name (unknown-tool answer), got: \
         {unbound_error}"
    );
    eprintln!("[probe] invoke after unbind: {unbound_error}");
    assert_eq!(
        asked(&store_log).len(),
        store_calls_after_unbind,
        "the refused call must not reach the unbound instance"
    );
    assert!(
        asked(&research_log).is_empty(),
        "the refused call must not mis-call the same-named research instance"
    );
    assert_eq!(disk(), baseline, "an unbind must not touch the disk");

    // ===== Mount re-pointed at another scope: the directory's own surface
    // assertion refuses the call without reaching the research instance. ===
    let _ = recovered_child.shutdown().await;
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
    let re_pointed = run(&entry, &["--name=Ann"]);
    assert!(
        !re_pointed.status.success(),
        "a re-pointed mount must refuse, got: {}",
        text_of(&re_pointed.stdout)
    );
    let re_pointed_error = text_of(&re_pointed.stderr);
    eprintln!("[probe] invoke against re-pointed mount: {re_pointed_error}");
    assert!(
        asked(&research_log).is_empty(),
        "the re-pointed call must not mis-call the research instance"
    );
    assert_eq!(disk(), baseline, "a re-pointed mount must not touch the disk");
    let _ = research_child.shutdown().await;
    Ok(())
}

/// The agent-scope twin of the lifecycle probe above: a published
/// agent:research directory keeps obeying its mount through a transient
/// disconnect, a refresh that cannot reach the mount, recovery, an unbind and
/// a mount re-pointed at the store scope. The two instances' call logs count
/// both sides of every verdict: the target research instance answers exactly
/// one greet per invocation — its label prefixes every answer — and the store
/// instance, the scope the mount is re-pointed to, is never asked.
#[cfg(unix)]
#[tokio::test]
async fn fs_agent_executions_obey_the_mount_across_lifecycle_changes() -> TestResult {
    run_test_with_timeout(
        "fs_agent_executions_obey_the_mount_across_lifecycle_changes",
        fs_agent_executions_obey_the_mount_across_lifecycle_changes_inner(),
    )
    .await
}

#[cfg(unix)]
async fn fs_agent_executions_obey_the_mount_across_lifecycle_changes_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let store_log = temp_dir.join("store-calls.log");
    let research_log = temp_dir.join("research-calls.log");
    let die_flag = temp_dir.join("research-die-flag");
    let template = ("MCPSTORE_FIXTURE_TEMPLATE", "1".to_string());
    for (args, step) in [
        (
            fixture_add_args(
                &config_path,
                "demo",
                &[
                    template.clone(),
                    ("MCPSTORE_FIXTURE_LABEL", "store".to_string()),
                    (
                        "MCPSTORE_FIXTURE_CALL_LOG",
                        store_log.display().to_string(),
                    ),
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
                    (
                        "MCPSTORE_FIXTURE_CALL_LOG",
                        research_log.display().to_string(),
                    ),
                    ("MCPSTORE_FIXTURE_FS", "1".to_string()),
                    (
                        "MCPSTORE_FIXTURE_DIE_FILE",
                        die_flag.display().to_string(),
                    ),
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
    let research_surface = [
        "--scope".to_string(),
        "agent".to_string(),
        "--agent".to_string(),
        "research".to_string(),
    ];
    let gateway_child = spawn_gateway_on(&daemon, port, &research_surface).await?;
    let home = temp_dir.join("home");
    let root = temp_dir.join("agent-lifecycle-fs");
    let text_of = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let publish_output = run_fs(
        &home,
        &fs_publish_args(&mount, "agent", Some("research"), &root, None),
        &[],
    );
    assert_success(&publish_output, "publish the agent:research scope");
    let manifest = || -> serde_json::Value {
        serde_json::from_str(&published_text(&root, ".mcpstore/fs.json"))
            .expect("a directory manifest")
    };
    assert_eq!(
        manifest()["binding"],
        serde_json::json!({
            "scope": ScopeRef::Agent {
                agent_id: "research".to_string()
            },
            "client_id": null
        })
    );

    // What the two instances were asked, in order: the instance count behind
    // every verdict below. The research log also carries the resource reads
    // of publish and refresh, so tool verdicts count `tool:greet` lines.
    let asked = |log: &Path| -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let greets = |log: &Path| {
        asked(log)
            .iter()
            .filter(|call| call.as_str() == "tool:greet")
            .count()
    };
    let entry = root.join("tools/greet");
    let run = |entry: &Path, args: &[&str]| -> Output {
        Command::new(entry)
            .args(args)
            .current_dir(&temp_dir)
            .env("HOME", &home)
            .output()
            .unwrap_or_else(|cause| panic!("failed to run {}: {cause}", entry.display()))
    };
    // Byte-for-byte disk state: no lifecycle change may delete or modify the
    // published directory behind the user's back.
    let disk = || -> Vec<(String, Vec<u8>)> {
        files_under(&root)
            .into_iter()
            .map(|path| {
                (
                    path.clone(),
                    std::fs::read(root.join(&path)).expect("a published file"),
                )
            })
            .collect()
    };
    let baseline = disk();

    // ===== Healthy: one greet reaches the directory's own research instance
    // per invocation — exactly, and labeled — and never the store instance. =
    let ran = |args: &[&str], greets_before: usize| {
        let output = run(&entry, args);
        assert!(
            output.status.success() && text_of(&output.stdout) == "research: Hello, Ann!",
            "{args:?}: status={}\nstdout=\n{}\nstderr=\n{}",
            output.status,
            text_of(&output.stdout),
            text_of(&output.stderr)
        );
        assert_eq!(
            greets(&research_log),
            greets_before + 1,
            "{args:?}: the research instance must answer exactly one more greet"
        );
    };
    ran(&["--name=Ann"], 0);
    ran(&["--name=Ann"], 1);
    assert!(
        asked(&store_log).is_empty(),
        "the store instance must never be asked by an agent:research directory"
    );
    assert_eq!(disk(), baseline, "a healthy call must not touch the disk");

    // ===== Transient disconnect of the research scope: the directory stays,
    // the call is refused by its own mount (no direct service line, no store
    // answer), and the same entry works again once the service is back. A
    // respawning upstream would make the call transparently reconnect, so the
    // probe pins the outage with the die file, as the store probe does. ====
    let disconnect = reqwest::Client::new()
        .post(format!(
            "{}/services/demo/disconnect?scope=agent&agent_id=research",
            daemon.core_url()
        ))
        .send()
        .await
        .map_err(|error| format!("disconnect failed: {error}"))?;
    assert!(
        disconnect.status().is_success(),
        "disconnect rejected: {}",
        disconnect.text().await.unwrap_or_default()
    );
    std::fs::write(&die_flag, b"die").map_err(|error| format!("touch die flag: {error}"))?;
    let research_after_disconnect = asked(&research_log).len();
    let disconnected = run(&entry, &["--name=Ann"]);
    assert!(
        !disconnected.status.success(),
        "a disconnected mount must not answer success: {}",
        text_of(&disconnected.stdout)
    );
    // The mount refuses out of its own surface: either the live catalog has
    // already dropped the tool (unknown-tool answer) or the call raced the
    // invalidation and the funnel answered the failed reconnect (transient
    // envelope). Both say "not available right now" from the bound mount;
    // neither is a success, a direct service line or another scope's answer.
    let combined = format!(
        "{}{}",
        text_of(&disconnected.stdout),
        text_of(&disconnected.stderr)
    );
    let transient_envelope = serde_json::from_str::<serde_json::Value>(
        text_of(&disconnected.stdout).trim(),
    )
    .ok()
    .and_then(|result| {
        result["content"][0]["text"]
            .as_str()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
    })
    .map(|envelope| {
        matches!(
            envelope["code"].as_str().unwrap_or_default(),
            "not_connected"
                | "connection_spawn_failed"
                | "connection_refused"
                | "connection_timed_out"
                | "connection_closed"
                | "handshake_failed"
                | "handshake_rejected"
                | "handshake_uncorrelated"
                | "service_unavailable"
        )
    })
    .unwrap_or(false);
    assert!(
        combined.contains("Unknown tool") || transient_envelope,
        "the disconnected entry must refuse with the mount's own answer (unknown-tool or \
         transient envelope), got: {combined}"
    );
    eprintln!("[probe] agent invoke during disconnect: {combined}");
    assert_eq!(
        asked(&research_log).len(),
        research_after_disconnect,
        "the failed call must not reach the service behind the gateway"
    );
    assert!(
        asked(&store_log).is_empty(),
        "the disconnected call must never fall through to the store instance"
    );
    assert_eq!(
        disk(),
        baseline,
        "a transient disconnect must not touch the disk"
    );
    std::fs::remove_file(&die_flag).map_err(|error| format!("clear die flag: {error}"))?;
    daemon
        .connect_service("demo", "scope=agent&agent_id=research")
        .await?;
    ran(&["--name=Ann"], 2);
    assert_eq!(disk(), baseline, "a reconnect must not touch the disk");

    // ===== Refresh that cannot reach the mount: the complete old generation
    // stays on disk, generation unchanged; recovery switches exactly once to
    // the complete new generation, lists the catalog without calling a tool,
    // and never reads the store instance. =====
    let _ = gateway_child.shutdown().await;
    let refresh = || {
        run_fs(
            &home,
            &[
                "refresh".to_string(),
                "--root".to_string(),
                root.display().to_string(),
            ],
            &[],
        )
    };
    let failed_refresh = refresh();
    assert!(
        !failed_refresh.status.success(),
        "refresh without the mount must fail: {}",
        text_of(&failed_refresh.stdout)
    );
    eprintln!(
        "[probe] agent refresh failure: {}",
        text_of(&failed_refresh.stderr)
    );
    assert_eq!(disk(), baseline, "a failed refresh must not touch the disk");
    assert_eq!(manifest()["generation"], 1, "the old generation must stay");

    let recovered_child = spawn_gateway_on(&daemon, port, &research_surface).await?;
    let greets_before_refresh = greets(&research_log);
    let refreshed = refresh();
    assert_success(&refreshed, "refresh after recovery");
    assert!(
        text_of(&refreshed.stdout).contains("generation 2"),
        "{}",
        text_of(&refreshed.stdout)
    );
    // The switch is complete: same tree shape, every entry byte-identical,
    // and only the manifest carries the new generation.
    assert_eq!(
        files_under(&root),
        baseline.iter().map(|(path, _)| path.clone()).collect::<Vec<_>>(),
        "the recovered generation must have the same tree shape"
    );
    for (path, bytes) in &baseline {
        if path == ".mcpstore/fs.json" {
            continue;
        }
        assert_eq!(
            std::fs::read(root.join(path)).expect("a recovered entry"),
            *bytes,
            "{path}: the recovered generation must carry the same bytes"
        );
    }
    assert_eq!(manifest()["generation"], 2);
    // From here the disk baseline is the recovered generation: the lifecycle
    // changes below may not move it either.
    let baseline = disk();
    assert_eq!(
        greets(&research_log),
        greets_before_refresh,
        "a refresh lists the catalog; it must not call a tool"
    );
    assert!(
        asked(&store_log).is_empty(),
        "an agent refresh must not read the store instance"
    );

    // ===== Unbind the agent scope: the old script's tool is gone from the
    // mount, the script refuses, and neither instance is called — the store
    // instance least of all. =====
    let unbind = reqwest::Client::new()
        .delete(format!(
            "{}/services/demo/scopes/agents/research",
            daemon.core_url()
        ))
        .send()
        .await
        .map_err(|error| format!("unbind failed: {error}"))?;
    assert!(
        unbind.status().is_success(),
        "unbind rejected: {}",
        unbind.text().await.unwrap_or_default()
    );
    let research_after_unbind = asked(&research_log).len();
    // The mount must drop the name itself (unknown-tool answer), not launder
    // the unbind into a store-level failure: poll past the event race.
    let mut unbound_error = String::new();
    for _ in 0..50 {
        let unbound = run(&entry, &["--name=Ann"]);
        unbound_error = format!(
            "{}{}",
            text_of(&unbound.stdout),
            text_of(&unbound.stderr)
        );
        if unbound_error.contains("Unknown tool: greet") {
            break;
        }
        assert!(
            !unbound.status.success(),
            "an unbound tool must refuse, got: {}",
            text_of(&unbound.stdout)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        unbound_error.contains("Unknown tool: greet"),
        "after unbind the mount itself must not know the name (unknown-tool answer), got: \
         {unbound_error}"
    );
    eprintln!("[probe] agent invoke after unbind: {unbound_error}");
    assert_eq!(
        asked(&research_log).len(),
        research_after_unbind,
        "the refused call must not reach the unbound instance"
    );
    assert!(
        asked(&store_log).is_empty(),
        "the refused call must not mis-call the store instance"
    );
    assert_eq!(disk(), baseline, "an unbind must not touch the disk");

    // ===== Mount re-pointed at the store scope: the old directory refuses on
    // its own surface assertion, and the store instance the mount now serves
    // is never asked — the old-instance zero half of the count. =====
    let _ = recovered_child.shutdown().await;
    let store_child = spawn_gateway_on(&daemon, port, &[]).await?;
    let re_pointed = run(&entry, &["--name=Ann"]);
    assert!(
        !re_pointed.status.success(),
        "a re-pointed mount must refuse, got: {}",
        text_of(&re_pointed.stdout)
    );
    let re_pointed_error = format!(
        "{}{}",
        text_of(&re_pointed.stdout),
        text_of(&re_pointed.stderr)
    );
    eprintln!("[probe] agent invoke against re-pointed mount: {re_pointed_error}");
    assert!(
        re_pointed_error.contains("fs_binding_mismatch"),
        "the refusal must be the surface assertion, got: {re_pointed_error}"
    );
    assert!(
        asked(&store_log).is_empty(),
        "the re-pointed call must not mis-call the store instance the mount now serves"
    );
    assert_eq!(
        asked(&research_log).len(),
        research_after_unbind,
        "the re-pointed call must not reach the research instance either"
    );
    assert_eq!(
        disk(),
        baseline,
        "a re-pointed mount must not touch the disk"
    );
    let _ = store_child.shutdown().await;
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

// ---- Launch slot bookkeeping: the round-6 verdict regressions ----

/// Poll an external pid until it has EXITED, zombie state included, without
/// touching /gateway/status: a status read reaps the exited child and heals
/// the very window the unreaped-retry test has to observe. A zombie is
/// exactly the unreaped window — the daemon still holds the dead child until
/// its watcher or the next launch resolves it.
#[cfg(unix)]
async fn wait_for_child_exit(pid: u32) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let output = tokio::process::Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
            .await?;
        let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !output.status.success() || state.starts_with('Z') {
            return Ok(());
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "gateway child {pid} never exited (state {state})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_retry_before_the_reap_keeps_the_last_ready_backend() -> TestResult {
    run_test_with_timeout(
        "gateway_retry_before_the_reap_keeps_the_last_ready_backend",
        gateway_retry_before_the_reap_keeps_the_last_ready_backend_inner(),
    )
    .await
}

/// A retry that lands while the previous launch's exited child is still
/// unreaped must resolve that terminal first: registering the retry's
/// candidate on top of the dead launch's pending state used to overwrite the
/// displaced backend, and the last ready backend — with its retained
/// mount — was lost for good.
#[cfg(unix)]
async fn gateway_retry_before_the_reap_keeps_the_last_ready_backend_inner() -> TestResult {
    use reqwest::StatusCode;

    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    for (service, agent, label) in [
        ("keep-svc", "keep", "KEEP"),
        ("bad-svc", "bad", "BAD"),
    ] {
        assert_success(
            &run_cli(&fixture_add_agent_args(
                &config_path,
                service,
                agent,
                &[("MCPSTORE_FIXTURE_LABEL", label.to_string())],
            )),
            &format!("add {service}"),
        );
    }
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    for service in ["keep-svc", "bad-svc"] {
        let agent = service.trim_end_matches("-svc");
        daemon
            .connect_service(service, &format!("scope=agent&agent_id={agent}"))
            .await?;
    }
    let port = reserve_local_port();
    let client = reqwest::Client::new();
    let ensure = |query: String| {
        let client = client.clone();
        let base = daemon.core_url();
        async move { client.post(format!("{base}/gateway/ensure?{query}")).send().await }
    };

    // Retained backend with a runtime-owned mount only it holds.
    let response = ensure(format!("scope=store&port={port}")).await?;
    assert!(
        response.status().is_success(),
        "store launch must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    let response = ensure(format!("scope=agent&agent_id=keep&port={port}")).await?;
    assert!(
        response.status().is_success(),
        "hot-adding keep must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep"), StatusCode::OK).await?;
    let response = client
        .post(format!("{}/gateway/stop", daemon.core_url()))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());

    // Held for the whole test: every launch onto it cannot bind.
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("blocker listener");
    let blocked = blocker.local_addr().expect("blocker port").port();
    let response = client
        .post(format!(
            "{}/gateway/start?scope=agent&agent_id=bad&port={blocked}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "start accepts before the child binds: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    let payload: serde_json::Value = response.json().await?;
    let pid = payload["data"]["pid"].as_u64().expect("start reports the child pid") as u32;
    // Wait the child out WITHOUT reading /gateway/status — the status read
    // reaps and would heal the unreaped window this test is about. The zombie
    // state is the window: exited, still held by the daemon.
    wait_for_child_exit(pid).await?;

    // The retry lands on the unreaped window with the SAME launch
    // parameters: the slot's dead candidate still matches, so the reuse path
    // registers without rebuilding — and that registration must not
    // overwrite the retained backend with the dead launch's candidate.
    let response = ensure(format!("scope=agent&agent_id=bad&port={blocked}")).await?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(
        !status.is_success() && body.contains("Failed to bind gateway listener"),
        "ensure onto an occupied port must fail at bind: {status} {body}"
    );
    drop(blocker);

    // The retained launch comes back and keep still serves.
    let response = ensure(format!("scope=store&port={port}")).await?;
    assert!(
        response.status().is_success(),
        "the retained launch must come back after the unreaped failure: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep"), StatusCode::OK).await?;
    let mount_client = connect_http_client(&format!("http://127.0.0.1:{port}/mcp/keep")).await?;
    assert_eq!(call_greet(&mount_client, "R").await?, "KEEP: Hello, R!");
    mount_client.cancel().await?;

    // A normal launch of the failed generation's scope still works.
    let response = ensure(format!("scope=agent&agent_id=bad&port={port}")).await?;
    assert!(
        response.status().is_success(),
        "bad must launch after the failed generation: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/bad"), StatusCode::OK).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_failed_reuse_launch_unwinds_the_mounts_it_added() -> TestResult {
    run_test_with_timeout(
        "gateway_failed_reuse_launch_unwinds_the_mounts_it_added",
        gateway_failed_reuse_launch_unwinds_the_mounts_it_added_inner(),
    )
    .await
}

/// A failed launch over a REUSED backend must unwind the caller-less mounts
/// it added: restore hands back the very same Arc, so without the recorded
/// additions the launch's scopes keep serving past the failure and the same
/// client's next activation fails against its own leftover path over and
/// over.
#[cfg(unix)]
async fn gateway_failed_reuse_launch_unwinds_the_mounts_it_added_inner() -> TestResult {
    use reqwest::StatusCode;

    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "good-svc",
            "good",
            &[("MCPSTORE_FIXTURE_LABEL", "GOOD".to_string())],
        )),
        "add good-svc",
    );
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "keep-svc",
            "keep",
            &[("MCPSTORE_FIXTURE_LABEL", "KEEP".to_string())],
        )),
        "add keep-svc",
    );
    seed_agent_plugin(&config_path, "good")?;
    seed_agent_plugin(&config_path, "keep")?;
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    daemon
        .connect_service("good-svc", "scope=agent&agent_id=good")
        .await?;
    daemon
        .connect_service("keep-svc", "scope=agent&agent_id=keep")
        .await?;
    let port = reserve_local_port();
    let client = reqwest::Client::new();
    let good_url = format!("http://127.0.0.1:{port}/mcp/good");

    // good activates before the launch: its mount comes up wired.
    let response = daemon.set_client_activation("good", true).await?;
    assert!(response["error"].is_null(), "activating good: {response}");
    let ensure_good = format!(
        "{}/gateway/ensure?scope=agent&agent_id=good&port={port}",
        daemon.core_url()
    );
    let response = client.post(&ensure_good).send().await?;
    assert!(
        response.status().is_success(),
        "the first good launch must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&good_url, StatusCode::OK).await?;
    let mount_client = connect_http_client(&good_url).await?;
    assert_eq!(call_greet(&mount_client, "R").await?, "GOOD: Hello, R!");
    mount_client.cancel().await?;
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=keep&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "hot-adding keep must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep"), StatusCode::OK).await?;
    let response = daemon.set_client_activation("good", false).await?;
    assert!(response["error"].is_null(), "deactivating good: {response}");
    wait_for_catalog_status(&good_url, StatusCode::NOT_FOUND).await?;
    let response = client
        .post(format!("{}/gateway/stop", daemon.core_url()))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());

    // The same launch parameters match the slot's retained backend — the
    // reuse path — and the port is occupied, so the launch fails at bind
    // after adding a caller-less good mount to the reused runtime.
    let blocker = std::net::TcpListener::bind(("127.0.0.1", port)).expect("blocker listener");
    let response = client.post(&ensure_good).send().await?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(
        !status.is_success() && body.contains("Failed to bind gateway listener"),
        "re-ensure good onto its own occupied port must fail at bind: {status} {body}"
    );
    drop(blocker);

    // The failed launch's addition must be gone: good activates cleanly and
    // binds again once the retained launch comes back.
    let response = daemon.set_client_activation("good", true).await?;
    assert!(
        response["error"].is_null(),
        "activating good after the failed reuse launch: {response}"
    );
    let response = client.post(&ensure_good).send().await?;
    assert!(
        response.status().is_success(),
        "good must launch after the failed reuse launch: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&good_url, StatusCode::OK).await?;
    let mount_client = connect_http_client(&good_url).await?;
    assert_eq!(call_greet(&mount_client, "R").await?, "GOOD: Hello, R!");
    mount_client.cancel().await?;

    // keep, covered before the launch, survives the unwind.
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=keep&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "keep must still hot-add after the failed reuse launch: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep"), StatusCode::OK).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_lifecycle_changes_survive_a_discarded_candidate() -> TestResult {
    run_test_with_timeout(
        "gateway_lifecycle_changes_survive_a_discarded_candidate",
        gateway_lifecycle_changes_survive_a_discarded_candidate_inner(),
    )
    .await
}

/// Lifecycle changes arriving inside an accepted-but-not-ready launch window
/// must wait for that launch's verdict: applying them to the pending
/// candidate lets a failed launch discard changes the caller already saw
/// confirmed — the deactivated path answering again after the restart, the
/// activated path 404.
#[cfg(unix)]
async fn gateway_lifecycle_changes_survive_a_discarded_candidate_inner() -> TestResult {
    use reqwest::StatusCode;

    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    for (service, agent, label) in [
        ("good-svc", "good", "GOOD"),
        ("other-svc", "other", "OTHER"),
        ("keep-svc", "keep", "KEEP"),
    ] {
        assert_success(
            &run_cli(&fixture_add_agent_args(
                &config_path,
                service,
                agent,
                &[("MCPSTORE_FIXTURE_LABEL", label.to_string())],
            )),
            &format!("add {service}"),
        );
    }
    seed_agent_plugin(&config_path, "good")?;
    seed_agent_plugin(&config_path, "other")?;
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    for service in ["good-svc", "other-svc", "keep-svc"] {
        let agent = service.trim_end_matches("-svc");
        daemon
            .connect_service(service, &format!("scope=agent&agent_id={agent}"))
            .await?;
    }
    let port = reserve_local_port();
    let client = reqwest::Client::new();

    // good activates before the launch: its mount comes up wired.
    let response = daemon.set_client_activation("good", true).await?;
    assert!(response["error"].is_null(), "activating good: {response}");
    let ensure_store = format!("{}/gateway/ensure?scope=store&port={port}", daemon.core_url());
    let response = client.post(&ensure_store).send().await?;
    assert!(
        response.status().is_success(),
        "store launch must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=keep&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "hot-adding keep must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep"), StatusCode::OK).await?;
    let response = client
        .post(format!("{}/gateway/stop", daemon.core_url()))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());

    // Held for the whole test: the accepted start fails at bind while dying.
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("blocker listener");
    let blocked = blocker.local_addr().expect("blocker port").port();
    let response = client
        .post(format!(
            "{}/gateway/start?scope=store&agent_scopes=bad&port={blocked}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "start accepts before the child binds: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );

    // Both lifecycle changes land inside the pending window. They must wait
    // for the launch's verdict and reconcile against the backend that will
    // actually serve, not the candidate a failed launch throws away.
    let response = daemon.set_client_activation("good", false).await?;
    assert!(
        response["error"].is_null(),
        "deactivating good inside the pending window: {response}"
    );
    let response = daemon.set_client_activation("other", true).await?;
    assert!(
        response["error"].is_null(),
        "activating other inside the pending window: {response}"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let status: serde_json::Value = client
            .get(format!("{}/gateway/status", daemon.core_url()))
            .send()
            .await?
            .json()
            .await?;
        if status["data"]["boot"]["phase"] == "failed" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the accepted start never reached a failed terminal: {status}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(blocker);
    let response = client.post(&ensure_store).send().await?;
    assert!(
        response.status().is_success(),
        "the original launch must come back: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );

    // The FIRST read after the restart must already see the ledger's state:
    // good deactivated and gone, other activated and bound, keep untouched.
    // Single reads, not polls — a poll would let the reconciler's periodic
    // tick heal a lost change and mask exactly this regression.
    let good_status = catalog_status(&format!("http://127.0.0.1:{port}/mcp/good")).await?;
    assert_eq!(
        good_status,
        StatusCode::NOT_FOUND,
        "the deactivated good must not serve after the restart"
    );
    let other_status = catalog_status(&format!("http://127.0.0.1:{port}/mcp/other")).await?;
    assert_eq!(
        other_status,
        StatusCode::OK,
        "the activated other must serve on the first read after the restart"
    );
    let mount_client = connect_http_client(&format!("http://127.0.0.1:{port}/mcp/other")).await?;
    assert_eq!(call_greet(&mount_client, "R").await?, "OTHER: Hello, R!");
    mount_client.cancel().await?;
    let keep_status = catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep")).await?;
    assert_eq!(keep_status, StatusCode::OK, "keep must keep serving");
    let mount_client = connect_http_client(&format!("http://127.0.0.1:{port}/mcp/keep")).await?;
    assert_eq!(call_greet(&mount_client, "R").await?, "KEEP: Hello, R!");
    mount_client.cancel().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_timed_out_activation_leaves_no_trace() -> TestResult {
    run_test_with_timeout(
        "gateway_timed_out_activation_leaves_no_trace",
        gateway_timed_out_activation_leaves_no_trace_inner(),
    )
    .await
}

/// A ClientActivate whose kernel deadline expires inside the settlement wait
/// must leave no trace. The wait is held open by a launch whose child is
/// suspended mid-start (alive, never ready, never reaped), so the dropped
/// future dies exactly where the old order wrote first and rolled back
/// never: the ledger entry, the agent binding, the mount and the projection
/// must all still be the pre-operation state on the next reconcile pass.
#[cfg(unix)]
async fn gateway_timed_out_activation_leaves_no_trace_inner() -> TestResult {
    use reqwest::StatusCode;

    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    for (service, agent, label) in [
        ("keep-svc", "keep", "KEEP"),
        ("bad-svc", "bad", "BAD"),
    ] {
        assert_success(
            &run_cli(&fixture_add_agent_args(
                &config_path,
                service,
                agent,
                &[("MCPSTORE_FIXTURE_LABEL", label.to_string())],
            )),
            &format!("add {service}"),
        );
    }
    seed_agent_plugin(&config_path, "keep")?;
    seed_agent_plugin(&config_path, "bad")?;
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    for service in ["keep-svc", "bad-svc"] {
        let agent = service.trim_end_matches("-svc");
        daemon
            .connect_service(service, &format!("scope=agent&agent_id={agent}"))
            .await?;
    }
    let port = reserve_local_port();
    let client = reqwest::Client::new();

    // Retained backend with keep mounted; bad was never activated.
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=store&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "store launch must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=keep&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "hot-adding keep must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep"), StatusCode::OK).await?;

    // Retire the proxy (the backend stays in the slot) and accept a launch
    // whose port is already occupied: once resumed the child can only fail
    // at bind; suspended before that, it stays alive without ever becoming
    // ready or exit-reaped — a settlement wait with no end of its own. A
    // live proxy would never allow a second launch, so the stop is what
    // opens the window.
    let response = client
        .post(format!("{}/gateway/stop", daemon.core_url()))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    let launch_port = reserve_local_port();
    let blocker =
        std::net::TcpListener::bind(("127.0.0.1", launch_port)).expect("blocker listener");
    let pid = start_suspended_launch(&daemon, &client, launch_port).await?;

    // The activation's deadline expires inside the settlement wait.
    let response = kernel_request(
        &daemon.socket,
        1,
        "ClientActivate",
        serde_json::json!({ "id": "bad" }),
        300,
    )
    .await?;
    assert!(
        !response["error"].is_null(),
        "the deadline must answer a timeout error: {response}"
    );
    assert!(
        response.to_string().contains("deadline exceeded"),
        "the error must be the kernel deadline: {response}"
    );

    // Nothing persisted: the ledger and the binding registry are untouched
    // (file reads — nothing serves while the launch is pending).
    let ledger: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
        daemon.data_dir.join("gateway-wired.json"),
    )?)?;
    assert!(
        ledger["entries"]
            .as_array()
            .is_none_or(|entries| entries.iter().all(|e| e["client_id"] != "bad")),
        "the timed-out activation must not write the ledger: {ledger}"
    );
    let bindings = std::fs::read_to_string(daemon.data_dir.join("client-agents.json"))
        .unwrap_or_default();
    assert!(
        !bindings.contains("\"bad\""),
        "the timed-out activation must not write the agent binding: {bindings}"
    );

    // Release the suspension: the child bind-fails and exits, the retained
    // backend comes back, and one reconcile pass later the pre-operation
    // state holds everywhere — keep serves, bad does not, nothing was
    // written by the dropped request. The blocker outlives the resume so
    // the woken child's bind can only fail.
    signal_process(pid, "CONT").await?;
    wait_for_child_exit(pid).await?;
    drop(blocker);
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=store&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "the retained launch must come back after the dropped request: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep"), StatusCode::OK).await?;
    let bad_status = catalog_status(&format!("http://127.0.0.1:{port}/mcp/bad")).await?;
    assert_eq!(
        bad_status,
        StatusCode::NOT_FOUND,
        "bad must still not serve after the reconcile pass"
    );
    let mount_client = connect_http_client(&format!("http://127.0.0.1:{port}/mcp/keep")).await?;
    assert_eq!(call_greet(&mount_client, "R").await?, "KEEP: Hello, R!");
    mount_client.cancel().await?;
    let ledger: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
        daemon.data_dir.join("gateway-wired.json"),
    )?)?;
    assert!(
        ledger["entries"]
            .as_array()
            .is_none_or(|entries| entries.iter().all(|e| e["client_id"] != "bad")),
        "the reconcile pass must keep the ledger clean of the dropped request: {ledger}"
    );
    Ok(())
}

/// Start a launch and suspend its child mid-start, so the launch stays
/// pending (child alive, never ready, never reaped) until the test resumes
/// it. The suspension is confirmed via the process state before returning:
/// a child that exited before the signal landed is reaped by the next
/// start's own resolution, and the launch is retried.
#[cfg(unix)]
async fn start_suspended_launch(
    daemon: &std::sync::Arc<TestDaemon>,
    client: &reqwest::Client,
    port: u16,
) -> Result<u32, Box<dyn std::error::Error>> {
    for _ in 0..5 {
        let response = client
            .post(format!(
                "{}/gateway/start?scope=store&port={port}",
                daemon.core_url()
            ))
            .send()
            .await?;
        assert!(
            response.status().is_success(),
            "start accepts before the child binds: {} {}",
            response.status(),
            response.text().await.unwrap_or_default()
        );
        let payload: serde_json::Value = response.json().await?;
        let pid = payload["data"]["pid"].as_u64().expect("start reports the child pid") as u32;
        signal_process(pid, "STOP").await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let output = tokio::process::Command::new("ps")
                .args(["-o", "state=", "-p", &pid.to_string()])
                .output()
                .await?;
            let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if state.starts_with('T') {
                return Ok(pid);
            }
            if !output.status.success() || state.is_empty() || state.starts_with('Z') {
                break; // exited before the suspension landed: retry the launch
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "gateway child {pid} neither stopped nor exited (state {state})"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    Err("the launch child always exited before the suspension landed".into())
}

/// Signal a process through /bin/kill — std has no signal API, and the
/// suspended launch child is what gives the settlement wait its window.
#[cfg(unix)]
async fn signal_process(pid: u32, signal: &str) -> Result<(), Box<dyn std::error::Error>> {
    let output = tokio::process::Command::new("kill")
        .args(["-s", signal, &pid.to_string()])
        .output()
        .await?;
    assert!(
        output.status.success(),
        "kill -s {signal} {pid} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_retry_in_the_unwind_window_mounts_good_itself() -> TestResult {
    run_test_with_timeout(
        "gateway_retry_in_the_unwind_window_mounts_good_itself",
        gateway_retry_in_the_unwind_window_mounts_good_itself_inner(),
    )
    .await
}

/// The window between a failed launch's restore (the runtime is handed back,
/// the mount it added is doomed) and its spawned unwind completing: a
/// same-options retry landing inside that window must wait the unwind out
/// and mount the scope itself. Adopting the doomed table instead answers
/// ready and then watches the mount vanish under it — or serves a leftover
/// orphan the launch that owned it already gave up.
#[cfg(unix)]
async fn gateway_retry_in_the_unwind_window_mounts_good_itself_inner() -> TestResult {
    use reqwest::StatusCode;

    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "good-svc",
            "good",
            &[("MCPSTORE_FIXTURE_LABEL", "GOOD".to_string())],
        )),
        "add good-svc",
    );
    seed_agent_plugin(&config_path, "good")?;
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    daemon
        .connect_service("good-svc", "scope=agent&agent_id=good")
        .await?;
    let port = reserve_local_port();
    let client = reqwest::Client::new();
    let ensure_good = format!(
        "{}/gateway/ensure?scope=agent&agent_id=good&port={port}",
        daemon.core_url()
    );

    // Good activates before any gateway exists (the ledger write stands
    // alone), the launch serves it, then the proxy retires (the backend
    // stays in the slot as the retained runtime). The deactivation reclaims
    // good's mount, so the failing reuse launch below has a scope to
    // hot-add — and to doom.
    let response = daemon.set_client_activation("good", true).await?;
    assert!(response["error"].is_null(), "activating good: {response}");
    let response = client.post(&ensure_good).send().await?;
    assert!(
        response.status().is_success(),
        "the first good launch must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    let response = daemon.set_client_activation("good", false).await?;
    assert!(response["error"].is_null(), "deactivating good: {response}");
    let response = client
        .post(format!("{}/gateway/stop", daemon.core_url()))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());

    // The failing reuse launch: its port is occupied, and it has already
    // hot-added good onto the reused runtime when the bind kills it. The
    // failure response returns right at the restore — the spawned unwind
    // may not have run yet.
    let blocker = std::net::TcpListener::bind(("127.0.0.1", port)).expect("blocker listener");
    let response = client.post(&ensure_good).send().await?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(
        !status.is_success() && body.contains("Failed to bind gateway listener"),
        "the failing reuse launch must fail at bind: {status} {body}"
    );

    // The retry fires while the unwind may still be in flight: it must wait
    // the doomed mount out, mount good itself, and serve it — first read
    // after ready, no polling, no healing window.
    drop(blocker);
    let response = client.post(&ensure_good).send().await?;
    assert!(
        response.status().is_success(),
        "the same-options retry must succeed in the unwind window: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    let good_status = catalog_status(&good_url(port)).await?;
    assert_eq!(
        good_status,
        StatusCode::OK,
        "good must serve on the retry's first read"
    );
    let mount_client = connect_http_client(&good_url(port)).await?;
    assert_eq!(call_greet(&mount_client, "R").await?, "GOOD: Hello, R!");
    mount_client.cancel().await?;
    Ok(())
}

fn good_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp/good")
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_custom_paths_serve_their_mount_root() -> TestResult {
    run_test_with_timeout(
        "gateway_custom_paths_serve_their_mount_root",
        gateway_custom_paths_serve_their_mount_root_inner(),
    )
    .await
}

/// The proxy router must not reserve fixed routes a configurable mount path
/// can land on: `/gateway` and `/gateway/launch` are legitimate generic
/// mount paths. Both must start ready with a working mount root POST (a
/// full MCP session) and a serving fs-catalog — a reserved literal route
/// once turned the `/gateway/launch` mount's root POST into a 405.
#[cfg(unix)]
async fn gateway_custom_paths_serve_their_mount_root_inner() -> TestResult {
    use reqwest::StatusCode;

    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_agent_args(
            &config_path,
            "good-svc",
            "good",
            &[("MCPSTORE_FIXTURE_LABEL", "GOOD".to_string())],
        )),
        "add good-svc",
    );
    seed_agent_plugin(&config_path, "good")?;
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    daemon
        .connect_service("good-svc", "scope=agent&agent_id=good")
        .await?;
    let client = reqwest::Client::new();

    for path in ["/gateway", "/gateway/launch"] {
        let port = reserve_local_port();
        let mount = format!("http://127.0.0.1:{port}{path}");
        let response = client
            .post(format!(
                "{}/gateway/ensure?scope=agent&agent_id=good&port={port}&path={path}",
                daemon.core_url()
            ))
            .send()
            .await?;
        assert!(
            response.status().is_success(),
            "the {path} launch must be accepted: {} {}",
            response.status(),
            response.text().await.unwrap_or_default()
        );
        // Ready: the generic mount answers its fs-catalog on the custom path.
        wait_for_catalog_status(&mount, StatusCode::OK).await?;
        // Mount root POST: a full MCP session over the custom path — a
        // reserved literal route would 405 the handshake.
        let mount_client = connect_http_client(&mount).await?;
        mount_client.cancel().await?;
        // The dedicated agent mount still serves beside the custom generic.
        wait_for_catalog_status(&good_url(port), StatusCode::OK).await?;
        let response = client
            .post(format!("{}/gateway/stop", daemon.core_url()))
            .send()
            .await?;
        assert!(response.status().is_success(), "{}", response.status());
    }
    Ok(())
}

/// Answer every connection with a fixed status and an empty JSON body — a
/// port squatter that looks alive to any 2xx-counting readiness probe.
#[cfg(unix)]
async fn serve_constant_status(
    port: u16,
    status: reqwest::StatusCode,
) -> Result<tokio::task::JoinHandle<()>, Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let reason = status.canonical_reason().unwrap_or("OK");
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
    );
    Ok(tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let head = head.clone();
            tokio::spawn(async move {
                let mut sink = [0u8; 4096];
                let _ = socket.read(&mut sink).await;
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    }))
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_probe_squatter_cannot_commit_a_launch() -> TestResult {
    run_test_with_timeout(
        "gateway_probe_squatter_cannot_commit_a_launch",
        gateway_probe_squatter_cannot_commit_a_launch_inner(reqwest::StatusCode::OK),
    )
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_probe_squatter_with_503_cannot_commit_a_launch() -> TestResult {
    run_test_with_timeout(
        "gateway_probe_squatter_with_503_cannot_commit_a_launch",
        gateway_probe_squatter_cannot_commit_a_launch_inner(reqwest::StatusCode::SERVICE_UNAVAILABLE),
    )
    .await
}

/// Readiness must attribute the probed 2xx to THIS launch before it counts:
/// a squatter holding the port and answering every probe cannot commit the
/// launch and retire the displaced backend — the launch still fails at its
/// own bind, and the retained backend keeps serving.
#[cfg(unix)]
async fn gateway_probe_squatter_cannot_commit_a_launch_inner(
    squatter_status: reqwest::StatusCode,
) -> TestResult {
    use reqwest::StatusCode;

    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    for (service, agent, label) in [
        ("keep-svc", "keep", "KEEP"),
        ("bad-svc", "bad", "BAD"),
    ] {
        assert_success(
            &run_cli(&fixture_add_agent_args(
                &config_path,
                service,
                agent,
                &[("MCPSTORE_FIXTURE_LABEL", label.to_string())],
            )),
            &format!("add {service}"),
        );
    }
    let daemon =
        TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
            .await?;
    daemon.seed_wired_ledger(&[])?;
    for service in ["keep-svc", "bad-svc"] {
        let agent = service.trim_end_matches("-svc");
        daemon
            .connect_service(service, &format!("scope=agent&agent_id={agent}"))
            .await?;
    }
    let port = reserve_local_port();
    let client = reqwest::Client::new();

    // Retained backend with a runtime-owned mount only it holds.
    let response = client
        .post(format!("{}/gateway/ensure?scope=store&port={port}", daemon.core_url()))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "store launch must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=keep&port={port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "hot-adding keep must succeed: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep"), StatusCode::OK).await?;
    let response = client
        .post(format!("{}/gateway/stop", daemon.core_url()))
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());

    // The squatter answers every probe while the launch's own child cannot
    // bind; whichever answer it gives, it must never commit the launch.
    let squatter_port = reserve_local_port();
    let squatter = serve_constant_status(squatter_port, squatter_status).await?;
    let response = client
        .post(format!(
            "{}/gateway/ensure?scope=agent&agent_id=bad&port={squatter_port}",
            daemon.core_url()
        ))
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    assert!(
        !status.is_success(),
        "a launch whose port is squatted must not answer ready: {status} {body}"
    );
    squatter.abort();

    // The launch died; the retained backend must still be the slot's
    // runtime — the squatter's 2xx must not have retired it.
    let response = client
        .post(format!("{}/gateway/ensure?scope=store&port={port}", daemon.core_url()))
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "the retained launch must come back after the squatted launch: {} {}",
        response.status(),
        response.text().await.unwrap_or_default()
    );
    wait_for_catalog_status(&format!("http://127.0.0.1:{port}/mcp/keep"), StatusCode::OK).await?;
    let mount_client = connect_http_client(&format!("http://127.0.0.1:{port}/mcp/keep")).await?;
    assert_eq!(call_greet(&mount_client, "R").await?, "KEEP: Hello, R!");
    mount_client.cancel().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_publish_reuses_the_proxy_that_just_became_ready() -> TestResult {
    run_test_with_timeout(
        "gateway_publish_reuses_the_proxy_that_just_became_ready",
        gateway_publish_reuses_the_proxy_that_just_became_ready_inner(),
    )
    .await
}

/// A publish (or any mcpfs management action) fired while the configured
/// gateway is still starting must reuse the child that just became ready:
/// deciding from the pre-wait running snapshot skips the hot-add and falls
/// into a second start — the child the panel was talking to gets replaced
/// (or its port double-bound) and the launch's own mounts vanish.
#[cfg(unix)]
async fn gateway_publish_reuses_the_proxy_that_just_became_ready_inner() -> TestResult {
    use reqwest::StatusCode;

    for same_port in [true, false] {
        let scenario = if same_port { "same-port" } else { "different-port" };
        let temp_dir = unique_temp_dir();
        let config_path = temp_dir.join("mcp.json");
        for (service, agent, label) in [
            ("keep-svc", "keep", "KEEP"),
            ("other-svc", "other", "OTHER"),
        ] {
            assert_success(
                &run_cli(&fixture_add_agent_args(
                    &config_path,
                    service,
                    agent,
                    &[("MCPSTORE_FIXTURE_LABEL", label.to_string())],
                )),
                &format!("add {service}"),
            );
        }
        let daemon =
            TestDaemon::start(&["--config-path".to_string(), config_path.display().to_string()])
                .await?;
        daemon.seed_wired_ledger(&[])?;
        for service in ["keep-svc", "other-svc"] {
            let agent = service.trim_end_matches("-svc");
            daemon
                .connect_service(service, &format!("scope=agent&agent_id={agent}"))
                .await?;
        }
        let client = reqwest::Client::new();
        let configured = daemon.gateway_port;
        // same-port: the launch takes the configured port itself;
        // different-port: the launch takes another free port and the
        // publish's own ensure resolves to the configured one.
        let launch_port = if same_port { configured } else { reserve_local_port() };

        // The start answers on acceptance; the publish fires into the
        // starting window.
        let start = {
            let client = client.clone();
            let base = daemon.core_url();
            async move {
                client
                    .post(format!(
                        "{base}/gateway/start?scope=store&agent_scopes=keep&port={launch_port}"
                    ))
                    .send()
                    .await
            }
        };
        let publish = {
            let client = client.clone();
            let base = daemon.core_url();
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                client
                    .post(format!("{base}/mcpfs/manage"))
                    .json(&serde_json::json!({ "scope": "other", "action": "publish" }))
                    .send()
                    .await
            }
        };
        let (start, publish) = tokio::join!(start, publish);
        let start = start?;
        assert!(
            start.status().is_success(),
            "{scenario}: start must accept: {} {}",
            start.status(),
            start.text().await.unwrap_or_default()
        );
        let start_payload: serde_json::Value = start.json().await?;
        let pid = start_payload["data"]["pid"].as_u64().expect("start reports the child pid") as u32;
        let publish = publish?;
        let publish_status = publish.status();
        let publish_body = publish.text().await.unwrap_or_default();
        assert!(
            publish_status.is_success(),
            "{scenario}: publish inside the starting window must reuse the ready child: \
             {publish_status} {publish_body}"
        );

        // The proxy that just became ready must still be the one serving:
        // same pid, keep still mounted, the published scope's mount live.
        let status: serde_json::Value = client
            .get(format!("{}/gateway/status", daemon.core_url()))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(
            status["data"]["pid"].as_u64().map(|value| value as u32),
            Some(pid),
            "{scenario}: the publish must not replace the child: {status}"
        );
        let base = format!("http://127.0.0.1:{launch_port}");
        wait_for_catalog_status(&format!("{base}/mcp/keep"), StatusCode::OK).await?;
        wait_for_catalog_status(&format!("{base}/mcp/other"), StatusCode::OK).await?;
        let mount_client = connect_http_client(&format!("{base}/mcp/keep")).await?;
        assert_eq!(call_greet(&mount_client, "R").await?, "KEEP: Hello, R!");
        mount_client.cancel().await?;
    }
    Ok(())
}

// ===== RR-07 · same-mount tool names keep routing to their instances =====

fn identity_fixture_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/identity_serial_mcp_server.py")
        .canonicalize()
        .expect("failed to resolve identity fixture server path")
}

/// Add args for the identity fixture: one stdio service whose single tool
/// (`whoami`, set per instance via `TOOL_NAME`) answers with its
/// `SCOPE_TAG` + pid, so two instances of the same service name under two
/// scopes answer with distinguishable identities.
fn identity_add_args(
    config_path: &Path,
    service_name: &str,
    scope_tag: &str,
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
        "--env".to_string(),
        format!("SCOPE_TAG={scope_tag}"),
        "--env".to_string(),
        "TOOL_NAME=whoami".to_string(),
    ];
    for (key, value) in extra_env {
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    args.push("--".to_string());
    args.push("python3".to_string());
    args.push(identity_fixture_script().display().to_string());
    args
}

fn identity_add_agent_args(
    config_path: &Path,
    service_name: &str,
    agent_id: &str,
    scope_tag: &str,
) -> Vec<String> {
    let mut args = identity_add_args(config_path, service_name, scope_tag, &[]);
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

/// Management-plane write through the daemon's existing HTTP API. Returns
/// (status, body) so assertions can require success explicitly.
async fn daemon_write_json(
    core_url: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<(reqwest::StatusCode, String), Box<dyn std::error::Error>> {
    let client = reqwest::Client::new();
    let url = format!("{core_url}{path}");
    let request = match (method, body) {
        ("PUT", Some(body)) => client.put(&url).json(&body),
        ("POST", Some(body)) => client.post(&url).json(&body),
        ("POST", None) => client.post(&url),
        ("DELETE", _) => client.delete(&url),
        _ => return Err(format!("unsupported management write: {method} {path}").into()),
    };
    let response = request.send().await?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    Ok((status, text))
}

/// Call a tool and read the identity JSON the fixture echoed. `Ok(identity)`
/// means the call routed somewhere; `Err(message)` carries the gateway's
/// refusal text (unknown tool etc.) for step assertions.
async fn call_identity(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    tool: &str,
) -> Result<(String, i64), String> {
    let result = client
        .call_tool(
            CallToolRequestParams::new(tool.to_string())
                .with_arguments(call_args(serde_json::json!({"payload": "ident"}))),
        )
        .await;
    match result {
        Ok(result) => {
            let text = result
                .content
                .first()
                .and_then(ContentBlock::as_text)
                .map(|text| text.text.clone())
                .unwrap_or_default();
            let value: serde_json::Value = serde_json::from_str(&text)
                .map_err(|error| format!("identity payload was not JSON: {error}: {text}"))?;
            let scope = value
                .get("scope")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| format!("identity payload has no scope: {text}"))?
                .to_string();
            let pid = value
                .get("pid")
                .and_then(serde_json::Value::as_i64)
                .ok_or_else(|| format!("identity payload has no pid: {text}"))?;
            Ok((scope, pid))
        }
        Err(error) => Err(error.to_string()),
    }
}

fn step_stamp(label: &str) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    eprintln!("[RR07] {nanos}ms {label}");
}

/// RR-07 T06: one client per mount (generic store `/mcp` + wired agent
/// `/mcp/claude`), both serving the same-named service `ident` whose
/// `whoami` tool echoes its instance identity. Walk the lifecycle —
/// connect, list, call, rename (service and tool level), disable, restore,
/// unbind — and after each convergence step verify the client's listed
/// names, the identity a call answers with, and that the sibling scope's
/// surface stays untouched. Management operations go through the daemon's
/// existing HTTP API; a management-side projection never stands in for a
/// client read. Concurrent reads after the final revocation must never
/// resurrect the revoked binding.
#[tokio::test]
async fn gateway_lifecycle_steps_keep_client_names_routed_to_their_instances() -> TestResult {
    run_test_with_timeout(
        "gateway_lifecycle_steps_keep_client_names_routed_to_their_instances",
        gateway_lifecycle_steps_keep_client_names_routed_to_their_instances_inner(),
    )
    .await
}

async fn gateway_lifecycle_steps_keep_client_names_routed_to_their_instances_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");

    assert_success(
        &run_cli(&identity_add_args(&config_path, "ident", "store-ident", &[])),
        "add store ident",
    );
    assert_success(
        &run_cli(&identity_add_agent_args(&config_path, "ident", "claude", "agent-ident")),
        "add agent ident",
    );

    let store_args = vec![
        "--config-path".to_string(),
        config_path.display().to_string(),
    ];
    let daemon = TestDaemon::start(&store_args).await?;

    let ledger = serde_json::json!({
        "entries": [{ "client_id": "claude", "applied_at_unix_ms": 0 }]
    });
    std::fs::write(
        temp_dir.join("gateway-wired.json"),
        serde_json::to_vec_pretty(&ledger)?,
    )?;

    let gateway_child = spawn_gateway(&daemon, &[]).await?;
    let core_url = daemon.core_url();
    let store_url = format!("http://127.0.0.1:{}/mcp", gateway_child.port);
    let agent_url = format!("http://127.0.0.1:{}/mcp/claude", gateway_child.port);
    let store_client = match connect_http_client(&store_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "store mount handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };
    let agent_client = match connect_http_client(&agent_url).await {
        Ok(client) => client,
        Err(error) => {
            let stderr_output = gateway_child.shutdown().await;
            return Err(format!(
                "agent mount handshake failed: {error}; stderr:\n{stderr_output}"
            )
            .into());
        }
    };

    // ---- connect + list: each mount publishes exactly its own whoami ----
    step_stamp("connect store ident");
    daemon.connect_service("ident", "scope=store").await?;
    let tools = wait_for_mount_tools(&store_client, &["whoami".to_string()], 15).await?;
    assert_eq!(tools, vec!["whoami".to_string()], "store mount must list whoami");
    step_stamp("connect agent ident");
    daemon
        .connect_service("ident", "scope=agent&agent_id=claude")
        .await?;
    let tools = wait_for_mount_tools(&agent_client, &["whoami".to_string()], 15).await?;
    assert_eq!(tools, vec!["whoami".to_string()], "agent mount must list whoami");

    // ---- call: same exposed name, two distinguishable identities ----
    let (store_scope, store_pid) = call_identity(&store_client, "whoami")
        .await
        .map_err(|message| format!("store whoami call failed: {message}"))?;
    assert_eq!(store_scope, "store-ident", "store mount call must answer the store instance");
    let (agent_scope, agent_pid) = call_identity(&agent_client, "whoami")
        .await
        .map_err(|message| format!("agent whoami call failed: {message}"))?;
    assert_eq!(agent_scope, "agent-ident", "agent mount call must answer the agent instance");
    assert_ne!(store_pid, agent_pid, "the two mounts must serve distinct fixture processes");
    step_stamp("identity calls routed to distinct instances");

    // ---- service-level rename: the bare single-service mount keeps listing
    // whoami; the projection replaces the service name for prefixed surfaces
    // only. Calls must still route to the store instance; the sibling mount
    // must not move. ----
    let (status, body) = daemon_write_json(
        &core_url,
        "PUT",
        "/services/ident/service_route?scope=store",
        Some(serde_json::json!({ "display_name": "ident-renamed" })),
    )
    .await?;
    assert!(
        status.is_success(),
        "service route rename rejected: {status} {body}"
    );
    step_stamp("service-level rename applied");
    let tools = wait_for_mount_tools(&store_client, &["whoami".to_string()], 15).await?;
    assert_eq!(
        tools,
        vec!["whoami".to_string()],
        "a bare-name single-service mount keeps its tool name through a service-level rename"
    );
    let (scope, _) = call_identity(&store_client, "whoami")
        .await
        .map_err(|message| format!("post-rename whoami call failed: {message}"))?;
    assert_eq!(scope, "store-ident", "rename must not move the route");
    let tools = mount_tool_names(&agent_client).await?;
    assert_eq!(tools, vec!["whoami".to_string()], "sibling mount must be untouched by the rename");

    // ---- tool-level rename: the exposed name changes client-visibly ----
    let (status, body) = daemon_write_json(
        &core_url,
        "PUT",
        "/services/ident/tool_routes/whoami?scope=store",
        Some(serde_json::json!({ "display_name": "whoami-renamed" })),
    )
    .await?;
    assert!(
        status.is_success(),
        "tool route rename rejected: {status} {body}"
    );
    step_stamp("tool-level rename applied");
    let tools = wait_for_mount_tools(&store_client, &["whoami-renamed".to_string()], 15).await?;
    assert_eq!(
        tools,
        vec!["whoami-renamed".to_string()],
        "tool-level rename must replace the exposed name in the client's list"
    );
    let refusal = call_identity(&store_client, "whoami").await;
    let message = refusal.expect_err("the old name must stop serving calls after the rename");
    assert!(
        message.contains("Unknown tool"),
        "the old name must be refused as unknown after the rename, got: {message}"
    );
    let (scope, _) = call_identity(&store_client, "whoami-renamed")
        .await
        .map_err(|message| format!("renamed tool call failed: {message}"))?;
    assert_eq!(scope, "store-ident", "the renamed name must route to the same instance");
    let tools = mount_tool_names(&agent_client).await?;
    assert_eq!(tools, vec!["whoami".to_string()], "sibling mount must keep its own name");

    // ---- disable: the service drops out of the mount client-visibly ----
    let (status, body) = daemon_write_json(
        &core_url,
        "PUT",
        "/services/ident/service_route?scope=store",
        Some(serde_json::json!({ "enabled": false })),
    )
    .await?;
    assert!(status.is_success(), "disable rejected: {status} {body}");
    step_stamp("disable applied");
    let tools = wait_for_mount_tools(&store_client, &[], 15).await?;
    assert_eq!(tools, Vec::<String>::new(), "disabled service must vanish from the mount");
    let refusal = call_identity(&store_client, "whoami-renamed").await;
    let message = refusal.expect_err("a disabled service's tool must not serve calls");
    assert!(
        message.contains("Unknown tool"),
        "the disabled tool must be refused as unknown, got: {message}"
    );
    let (scope, _) = call_identity(&agent_client, "whoami")
        .await
        .map_err(|message| format!("agent call during store disable failed: {message}"))?;
    assert_eq!(scope, "agent-ident", "sibling mount must keep serving through the disable");

    // ---- restore: the rename survives the disable/enable round trip ----
    let (status, body) = daemon_write_json(
        &core_url,
        "PUT",
        "/services/ident/service_route?scope=store",
        Some(serde_json::json!({ "enabled": true })),
    )
    .await?;
    assert!(status.is_success(), "restore rejected: {status} {body}");
    step_stamp("restore applied");
    let tools = wait_for_mount_tools(&store_client, &["whoami-renamed".to_string()], 15).await?;
    assert_eq!(
        tools,
        vec!["whoami-renamed".to_string()],
        "restore must bring the service back with its tool-level rename intact"
    );
    let (scope, _) = call_identity(&store_client, "whoami-renamed")
        .await
        .map_err(|message| format!("post-restore call failed: {message}"))?;
    assert_eq!(scope, "store-ident", "post-restore calls must route to the store instance");

    // ---- unbind: the store binding dies; the agent binding survives ----
    let (status, body) = daemon_write_json(
        &core_url,
        "DELETE",
        "/services/ident/scopes/store",
        None,
    )
    .await?;
    assert!(status.is_success(), "unbind rejected: {status} {body}");
    step_stamp("unbind applied");
    let tools = wait_for_mount_tools(&store_client, &[], 20).await?;
    assert_eq!(tools, Vec::<String>::new(), "unbind must empty the store mount");

    // Concurrent reads after revocation: neither the revoked name nor the
    // revoked binding may come back, whatever the refresh interleaving.
    // Each hammer asserts its expected outcome internally; a returned Err is
    // a resurrection (a call got answered, a list came back non-empty, or a
    // transport error).
    let mut hammers: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>>>>> =
        Vec::new();
    for _ in 0..8 {
        let client = &store_client;
        hammers.push(Box::pin(async move {
            match call_identity(client, "whoami-renamed").await {
                Err(message) => {
                    assert!(
                        message.contains("Unknown tool"),
                        "post-unbind concurrent calls must stay refused as unknown, got: {message}"
                    );
                    Ok("refused".to_string())
                }
                Ok(identity) => Err(format!("call answered: {identity:?}")),
            }
        }));
    }
    for _ in 0..8 {
        let client = &store_client;
        hammers.push(Box::pin(async move {
            match mount_tool_names(client).await {
                Ok(names) if names.is_empty() => Ok("empty".to_string()),
                Ok(names) => Err(format!("listed non-empty after unbind: {names:?}")),
                Err(error) => Err(error.to_string()),
            }
        }));
    }
    let outcomes = futures_util::future::join_all(hammers).await;
    for outcome in outcomes {
        if let Err(message) = outcome {
            panic!("post-unbind concurrent read resurrected the binding: {message}");
        }
    }
    let (scope, _) = call_identity(&agent_client, "whoami")
        .await
        .map_err(|message| format!("agent call after store unbind failed: {message}"))?;
    assert_eq!(scope, "agent-ident", "the agent binding must survive the store unbind");
    let tools = mount_tool_names(&agent_client).await?;
    assert_eq!(tools, vec!["whoami".to_string()], "agent mount keeps its own tool");

    store_client.cancel().await?;
    agent_client.cancel().await?;
    let _ = gateway_child.shutdown().await;
    Ok(())
}

// ---- RR-09: publish warnings match what was actually published, per category ----

fn capability_fixture_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/capability_serial_mcp_server.py")
        .canonicalize()
        .expect("failed to resolve capability fixture server path")
}

fn capability_add_args(
    config_path: &Path,
    service_name: &str,
    scope: &str,
    agent: Option<&str>,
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
    ];
    if let Some(agent) = agent {
        args.extend([
            "--scope".to_string(),
            scope.to_string(),
            "--agent".to_string(),
            agent.to_string(),
        ]);
    }
    args.extend([
        "--transport".to_string(),
        "stdio".to_string(),
        "--env".to_string(),
        format!("PYTHONPATH={pythonpath}"),
    ]);
    for (key, value) in extra_env {
        args.push("--env".to_string());
        args.push(format!("{key}={value}"));
    }
    args.push("--".to_string());
    args.push("python3".to_string());
    args.push(capability_fixture_script().display().to_string());
    args
}

fn capability_publish_args(mount: &str, scope: &str, agent: Option<&str>, out: &Path) -> Vec<String> {
    let mut args = vec![
        "publish".to_string(),
        "--scope".to_string(),
        scope.to_string(),
        "--mount".to_string(),
        mount.to_string(),
        "--out".to_string(),
        out.display().to_string(),
    ];
    if let Some(agent) = agent {
        args.extend(["--agent".to_string(), agent.to_string()]);
    }
    args
}

#[tokio::test]
async fn fs_publish_warns_only_for_genuinely_failed_categories() -> TestResult {
    run_test_with_timeout(
        "fs_publish_warns_only_for_genuinely_failed_categories",
        fs_publish_warns_only_for_genuinely_failed_categories_inner(),
    )
    .await
}

/// A tools-only service (no prompts or resources capability) must publish its
/// tools without any warning and keep its directory; a service whose resources
/// listing fails at runtime must be warned about the failed categories only,
/// while its tools stay published, in the tree, in the manifest and in the
/// counts — identically for the first publication and for a refresh, on the
/// store scope and on an agent scope. A refresh after recovery fills the
/// missing entries in and drops the old warnings.
async fn fs_publish_warns_only_for_genuinely_failed_categories_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    let fail_file = temp_dir.join("resources-down");
    let toolsonly_env = [
        ("CAPS", "tools".to_string()),
        ("TOOL_NAME", "whoami".to_string()),
    ];
    let flaky_env = [
        ("CAPS", "tools,resources".to_string()),
        ("TOOL_NAME", "greet".to_string()),
        ("FAIL_RESOURCES_FILE", fail_file.display().to_string()),
    ];
    for (args, step) in [
        (
            capability_add_args(&config_path, "toolsonly", "store", None, &toolsonly_env),
            "add store toolsonly",
        ),
        (
            capability_add_args(
                &config_path,
                "toolsonly",
                "agent",
                Some("claude"),
                &toolsonly_env,
            ),
            "add agent toolsonly",
        ),
        (
            capability_add_args(&config_path, "flaky", "store", None, &flaky_env),
            "add store flaky",
        ),
        (
            capability_add_args(&config_path, "flaky", "agent", Some("claude"), &flaky_env),
            "add agent flaky",
        ),
    ] {
        assert_success(&run_cli(&args), step);
    }
    let daemon = TestDaemon::start(&[
        "--config-path".to_string(),
        config_path.display().to_string(),
    ])
    .await?;
    daemon.connect_service("toolsonly", "scope=store").await?;
    daemon.connect_service("flaky", "scope=store").await?;
    daemon
        .connect_service("toolsonly", "scope=agent&agent_id=claude")
        .await?;
    daemon
        .connect_service("flaky", "scope=agent&agent_id=claude")
        .await?;
    let port = reserve_local_port();
    let mount = format!("http://127.0.0.1:{port}/mcp");
    let gateway_child = spawn_gateway_on(&daemon, port, &[]).await?;
    let home = temp_dir.join("home");
    let text_of = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let manifest = |root: &Path| -> serde_json::Value {
        serde_json::from_str(&published_text(root, ".mcpstore/fs.json"))
            .expect("a directory manifest")
    };
    let refresh = |root: &Path| {
        run_fs(
            &home,
            &[
                "refresh".to_string(),
                "--root".to_string(),
                root.display().to_string(),
            ],
            &[],
        )
    };
    // The category warnings the harness expects while the failure is up.
    let category_warns = |stderr: &str| {
        assert!(
            stderr.contains("[Warn] flaky resources could not be listed"),
            "the warning must name the service and the failed category:\n{stderr}"
        );
        assert!(
            stderr.contains("flaky resource templates could not be listed"),
            "the warning must name the template category too:\n{stderr}"
        );
        assert!(
            !stderr.contains("toolsonly"),
            "a tools-only service must publish silently, without a warning:\n{stderr}"
        );
    };

    // ---- store scope: first publication with flaky's resources down ----
    std::fs::write(&fail_file, b"down")?;
    let root = temp_dir.join("scope-fs");
    let published = run_fs(
        &home,
        &capability_publish_args(&mount, "store", None, &root),
        &[],
    );
    assert_success(&published, "publish the store scope");
    category_warns(&text_of(&published.stderr));
    let tree = [
        ".mcpstore/fs.json",
        "flaky/tools/greet",
        "search",
        "tools/greet",
        "tools/whoami",
        "toolsonly/tools/whoami",
    ];
    assert_eq!(
        files_under(&root),
        tree,
        "both services' tools must be published, with their service directories, while only \
         flaky's resources are absent"
    );
    assert_eq!(
        manifest(&root)["services"],
        serde_json::json!(["flaky", "toolsonly"]),
        "the manifest must list both services"
    );
    assert!(
        text_of(&published.stdout)
            .contains("2 tools, 0 resources, 0 skill files, 0 prompts, 0 resource templates in 5 \
                       files"),
        "{}",
        text_of(&published.stdout)
    );

    // ---- refresh under the same failure obeys the same semantics ----
    let refreshed = refresh(&root);
    assert_success(&refreshed, "refresh the store scope");
    category_warns(&text_of(&refreshed.stderr));
    assert_eq!(files_under(&root), tree);
    assert_eq!(manifest(&root)["generation"], 2);

    // ---- recovery: the refresh fills the entries in and drops the warnings ----
    std::fs::remove_file(&fail_file)?;
    let refreshed = refresh(&root);
    assert_success(&refreshed, "refresh the recovered store scope");
    let stderr = text_of(&refreshed.stderr);
    assert!(
        !stderr.contains("[Warn]"),
        "no category may stay warned after it recovered:\n{stderr}"
    );
    let recovered_tree = [
        ".mcpstore/fs.json",
        "flaky/resources/fixture/docs/readme",
        "flaky/tools/greet",
        "resources/fixture/docs/readme",
        "search",
        "tools/greet",
        "tools/whoami",
        "toolsonly/tools/whoami",
    ];
    assert_eq!(files_under(&root), recovered_tree);
    assert_eq!(
        published_text(&root, "resources/fixture/docs/readme"),
        "Fixture resource body."
    );
    assert!(
        text_of(&refreshed.stdout).contains("2 tools, 1 resources, 0 skill files, 0 prompts, 0 \
                                            resource templates in 7 files"),
        "{}",
        text_of(&refreshed.stdout)
    );
    assert_eq!(manifest(&root)["generation"], 3);

    // ---- agent scope: the same publication and refresh semantics ----
    let _ = gateway_child.shutdown().await;
    let agent_child = spawn_gateway_on(
        &daemon,
        port,
        &[
            "--scope".to_string(),
            "agent".to_string(),
            "--agent".to_string(),
            "claude".to_string(),
        ],
    )
    .await?;
    std::fs::write(&fail_file, b"down")?;
    let agent_root = temp_dir.join("agent-fs");
    let published = run_fs(
        &home,
        &capability_publish_args(&mount, "agent", Some("claude"), &agent_root),
        &[],
    );
    assert_success(&published, "publish the agent scope");
    category_warns(&text_of(&published.stderr));
    assert_eq!(files_under(&agent_root), tree);
    assert_eq!(
        manifest(&agent_root)["services"],
        serde_json::json!(["flaky", "toolsonly"])
    );
    let refreshed = refresh(&agent_root);
    assert_success(&refreshed, "refresh the agent scope");
    category_warns(&text_of(&refreshed.stderr));
    assert_eq!(files_under(&agent_root), tree);
    std::fs::remove_file(&fail_file)?;
    let refreshed = refresh(&agent_root);
    assert_success(&refreshed, "refresh the recovered agent scope");
    let stderr = text_of(&refreshed.stderr);
    assert!(
        !stderr.contains("[Warn]"),
        "no category may stay warned after it recovered:\n{stderr}"
    );
    assert_eq!(files_under(&agent_root), recovered_tree);
    assert_eq!(
        published_text(&agent_root, "resources/fixture/docs/readme"),
        "Fixture resource body."
    );

    let _ = agent_child.shutdown().await;
    Ok(())
}


// ---- RR-11: stop, unbind and delete are separate, explicit operations ----

/// Run the CLI against a running test daemon (kernel socket + pid file).
fn run_cli_on_daemon(daemon: &TestDaemon, config_path: &Path, args: &[String]) -> Output {
    Command::new(cli_bin())
        .args(args)
        .current_dir(repo_root())
        .env("MCPSTORE_SOCKET", daemon.socket_path())
        .env("MCPSTORE_PID", daemon.pid_path(config_path))
        .output()
        .expect("failed to run mcpstore cli against the daemon")
}

#[tokio::test]
async fn definition_delete_is_explicit_and_keeps_scoped_bindings() -> TestResult {
    run_test_with_timeout(
        "definition_delete_is_explicit_and_keeps_scoped_bindings",
        definition_delete_is_explicit_and_keeps_scoped_bindings_inner(),
    )
    .await
}

/// A definition, a scope binding and a running instance are three objects:
/// stopping an instance does not unbind it; unbinding one scope leaves the
/// other scope's binding and the definition alone; an explicit delete refuses
/// while bindings remain, naming them; after the last unbind the definition is
/// still queryable and only then deletable without editing config files or
/// calling the HTTP API; the deletion persists across a daemon restart and
/// leaves every other service untouched.
async fn definition_delete_is_explicit_and_keeps_scoped_bindings_inner() -> TestResult {
    let temp_dir = unique_temp_dir();
    let config_path = temp_dir.join("mcp.json");
    assert_success(
        &run_cli(&fixture_add_args(&config_path, "demo", &[])),
        "add store demo",
    );
    assert_success(
        &run_cli(&fixture_add_agent_args(&config_path, "demo", "claude", &[])),
        "add agent demo",
    );
    assert_success(
        &run_cli(&fixture_add_args(&config_path, "keeper", &[])),
        "add store keeper",
    );
    let daemon = TestDaemon::start(&[
        "--config-path".to_string(),
        config_path.display().to_string(),
    ])
    .await?;
    let text_of = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let cli = |args: &[&str]| -> Output {
        let owned: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        run_cli_on_daemon(&daemon, &config_path, &owned)
    };
    let refused = |output: &Output, step: &str, expected: &str| {
        assert!(
            !output.status.success() && text_of(&output.stderr).contains(expected),
            "{step}: status={}\nstdout=\n{}\nstderr=\n{}",
            output.status,
            text_of(&output.stdout),
            text_of(&output.stderr)
        );
    };

    daemon.connect_service("demo", "scope=store").await?;

    // ---- stopping an instance does not unbind it ----
    assert_success(&cli(&["disconnect", "demo"]), "stop the demo instance");
    let stopped = cli(&["get", "demo"]);
    assert_success(&stopped, "get still answers after the stop");
    assert!(
        text_of(&stopped.stdout).contains("demo"),
        "the stopped instance stays queryable: {}",
        text_of(&stopped.stdout)
    );

    // ---- unbinding one scope leaves the other scope and the definition ----
    assert_success(&cli(&["remove", "demo"]), "unbind the store scope");
    let agent_side = cli(&["get", "demo", "--scope", "agent", "--agent", "claude"]);
    assert_success(&agent_side, "the agent binding survives the store unbind");

    // ---- the explicit delete refuses while a binding remains ----
    refused(
        &cli(&["delete", "demo"]),
        "delete with a binding left",
        "still bound",
    );
    refused(
        &cli(&["delete", "demo"]),
        "delete explains which binding blocks it",
        "agent(claude)",
    );

    // ---- after the last unbind the definition stays queryable ----
    assert_success(
        &cli(&["remove", "demo", "--scope", "agent", "--agent", "claude"]),
        "unbind the agent scope",
    );
    let bare = cli(&["get", "demo"]);
    assert_success(&bare, "the definition answers after the last unbind");
    assert!(
        text_of(&bare.stdout).contains("demo"),
        "the bare definition is queryable without any binding: {}",
        text_of(&bare.stdout)
    );

    // ---- the explicit delete then succeeds, once ----
    let deleted = cli(&["delete", "demo"]);
    assert_success(&deleted, "delete the bare definition");
    assert!(
        text_of(&deleted.stdout).contains("demo"),
        "the delete success message names the definition: {}",
        text_of(&deleted.stdout)
    );
    refused(
        &cli(&["delete", "demo"]),
        "delete again",
        "service_not_found",
    );

    // ---- nothing else moved ----
    assert_success(&cli(&["get", "keeper"]), "keeper is untouched");

    // ---- the deletion survives a daemon restart, nothing replays ----
    drop(daemon);
    let restarted = TestDaemon::start(&[
        "--config-path".to_string(),
        config_path.display().to_string(),
    ])
    .await?;
    let cli = |args: &[&str]| -> Output {
        let owned: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        run_cli_on_daemon(&restarted, &config_path, &owned)
    };
    let listing = cli(&["list", "--output", "json"]);
    assert_success(&listing, "list after the restart");
    let listed = text_of(&listing.stdout);
    assert!(
        !listed.contains("\"demo\""),
        "the deleted definition must not come back after a restart: {listed}"
    );
    assert!(
        listed.contains("keeper"),
        "the untouched service must survive the restart: {listed}"
    );
    let _ = restarted.socket_path();
    Ok(())
}
