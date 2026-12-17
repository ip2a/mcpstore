//! Integration test compiled against the library WITHOUT `cfg(test)`, so the
//! production protocol request timeout applies. The unit suite shortens that
//! timeout to 100ms, which would pre-empt the connect hard budget inside
//! tool sync — the real hard-timeout cancellation e2e has to live here.
//!
//! Journey: the raw-JSON-RPC fixture answers the handshake and the startup
//! pings, then parks inside tools/list; the connect hard budget cancels the
//! span THERE, and the recorded failure phase must be Tools — stamped at the
//! cancellation point by the attempt slot — never a phase guessed from the
//! caller's flags.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use mcpstore::{
    FailureCode, FailurePhase, JsonStoreConfig, PanelRole, ScopeRef, ServerConfig,
    ServiceInstanceKey, StoreOptions, MCPStore,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time before unix epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("mcpstore-{tag}-{nanos}"));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_hard_timeout_inside_tool_sync_records_the_tools_phase() {
    let fixture_dir = unique_temp_dir("tools-phase");
    let config_path = fixture_dir.join("mcp.json");
    std::fs::write(
        fixture_dir.join("config.toml"),
        "[health_check]\nconnect_hard_timeout = 3\n",
    )
    .expect("write app config");
    let store = MCPStore::setup_with_options(StoreOptions {
        config_path: Some(config_path.to_string_lossy().to_string()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some("test-tools-phase-integration".to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .expect("store setup");

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("satellite/cli/tests/fixtures/execution_mcp_server.py");
    let mut env = HashMap::new();
    env.insert(
        "MCPSTORE_FIXTURE_TOOLS_LIST_DELAY".to_string(),
        "8".to_string(),
    );
    let config = ServerConfig {
        command: Some("python3".to_string()),
        args: vec![fixture.display().to_string()],
        env,
        transport: Some("stdio".to_string()),
        ..ServerConfig::default()
    };

    store
        .add_service("slowtools", config)
        .await
        .expect("add service");
    let instance_id = ServiceInstanceKey::new("slowtools", ScopeRef::Store).instance_id();

    let started = std::time::Instant::now();
    let error = store
        .connect_service(instance_id)
        .await
        .expect_err("the stalled tool sync must fail the connect");
    let elapsed = started.elapsed();
    assert!(
        matches!(error.code(), FailureCode::ConnectionTimedOut),
        "the hard budget must be the failure: {error}"
    );
    assert!(error.to_string().contains("hard timeout"), "{error}");
    assert!(
        elapsed < std::time::Duration::from_secs(7),
        "the hard budget (3s) must cancel the span well before the fixture's 8s stall ends: {elapsed:?}"
    );

    let state = store
        .service_state_entry(instance_id)
        .await
        .expect("state readable");
    assert_eq!(
        state.failure.as_ref().map(|failure| failure.phase),
        Some(FailurePhase::Tools),
        "a span cancelled inside tool sync records the Tools phase: {state:?}"
    );

    std::fs::remove_dir_all(fixture_dir).ok();
}

/// A stdio config running the handshake-fallback fixture; every process the
/// connect spawns appends its pid to `pid_log`, in spawn order.
fn fallback_fixture_config(
    fixture_dir: &Path,
    pid_log: &Path,
    discover: &str,
    initialize: &str,
) -> ServerConfig {
    let script = fixture_dir.join("handshake_fallback_server.py");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("satellite/cli/tests/fixtures/handshake_fallback_server.py");
    std::fs::copy(&source, &script).expect("copy fallback fixture next to its config");
    let mut env = HashMap::new();
    env.insert(
        "MCPSTORE_FIXTURE_PID_LOG".to_string(),
        pid_log.display().to_string(),
    );
    env.insert("MCPSTORE_FIXTURE_DISCOVER".to_string(), discover.to_string());
    env.insert(
        "MCPSTORE_FIXTURE_INITIALIZE".to_string(),
        initialize.to_string(),
    );
    ServerConfig {
        command: Some("python3".to_string()),
        args: vec![script.display().to_string()],
        env,
        transport: Some("stdio".to_string()),
        // Discover mode is what probes `server/discover` first; the fallback
        // successor runs the legacy `initialize` handshake.
        mcpstore: Some(mcpstore::config::McpStoreExtension {
            scopes: mcpstore::config::ScopeDeclarations::store_only(),
            lifecycle: None,
            handshake_mode: Some(mcpstore::config::HandshakeMode::Discover),
            protocol_version: None,
            revision: 1,
            extra: Default::default(),
        }),
        ..ServerConfig::default()
    }
}

fn logged_pids(pid_log: &Path) -> Vec<u32> {
    std::fs::read_to_string(pid_log)
        .expect("fixture processes logged their pids")
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

fn pid_alive(pid: u32) -> bool {
    // Three-way observation, never a swallowed failure: a live stat reads
    // alive, a zombie (kill landed, reap pending) or an unknown pid reads
    // gone — and any other ps failure PANICS, because a broken query
    // reading as "gone" would fake every liveness assertion in the suite.
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("the ps query itself must work for liveness to be observable");
    let stat = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() {
        assert!(
            !stat.is_empty(),
            "ps -p {pid} succeeded but reported no stat line"
        );
        !stat.starts_with('Z')
    } else {
        // ps exits 1 with no output for an unknown pid; any other failure
        // is a broken query, not an exit.
        let code = output.status.code().unwrap_or(-1);
        assert!(
            code == 1 && stat.is_empty(),
            "ps -p {pid} failed (exit {code}): {}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }
}

/// The process group a pid belongs to (panics on a broken query).
fn pid_group(pid: u32) -> u32 {
    let output = std::process::Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .expect("the ps query itself must work for group identity to be observable");
    let pgid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert!(
        output.status.success() && !pgid.is_empty(),
        "ps -o pgid= -p {pid} failed (exit {:?}, output {pgid:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    pgid.parse().expect("pgid is a number")
}

async fn wait_pid_gone(pid: u32, window: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + window;
    while std::time::Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    !pid_alive(pid)
}

fn fallback_store(tag: &str, config_path: &Path) -> std::sync::Arc<mcpstore::MCPStore> {
    mcpstore::MCPStore::setup_with_options(StoreOptions {
        config_path: Some(config_path.to_string_lossy().to_string()),
        store: Some(JsonStoreConfig::memory()),
        namespace: Some(tag.to_string()),
        diagnostics: None,
        panel: PanelRole::ControlPanel,
    })
    .expect("store setup")
}

/// A discover reply that is response-shaped but invalid (missing the
/// REQUIRED resultType) must fail the handshake as a PROTOCOL failure: the
/// process demonstrably spoke the protocol, so the verdict carries the
/// protocol message — never the "service process exited during startup"
/// misclassification (the exit the error path observes is this connect's
/// own teardown closing the child's stdin, not a startup crash).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_discover_reply_reports_the_protocol_not_a_crash() {
    let fixture_dir = unique_temp_dir("malformed-discover");
    let pid_log = fixture_dir.join("pids.log");
    let store = fallback_store(
        "test-malformed-discover",
        &fixture_dir.join("mcp.json"),
    );
    let mut config = fallback_fixture_config(&fixture_dir, &pid_log, "ok", "ok");
    config.env.insert(
        "MCPSTORE_FIXTURE_DISCOVER_RESULT_TYPE".to_string(),
        "malformed".to_string(),
    );
    store
        .add_service("malformed", config)
        .await
        .expect("add service");
    let instance_id = ServiceInstanceKey::new("malformed", ScopeRef::Store).instance_id();

    let error = store
        .connect_service(instance_id)
        .await
        .expect_err("the malformed discover reply must fail the connect");
    let message = error.to_string();
    assert!(
        !message.contains("exited during startup"),
        "a process that answered with a (malformed) reply is not a startup crash: {message}"
    );

    let pids = logged_pids(&pid_log);
    assert_eq!(pids.len(), 1, "no fallback for a response-shaped rejection");
    assert!(
        wait_pid_gone(pids[0], std::time::Duration::from_secs(3)).await,
        "the failed connect must not leave its process behind"
    );
    std::fs::remove_dir_all(fixture_dir).ok();
}

/// The first process of an Auto-mode connect answers the handshake but
/// rejects `server/discover` with -32601 and exits naturally; the fallback
/// successor completes the connect and commits as a NEW generation. The old
/// process's exit report carries the old generation and must be dropped:
/// the committed fallback connection stays Running, healthy, with no
/// failure — the old reap-then-report world tore the successor down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_success_survives_the_failed_generations_exit_report() {
    let fixture_dir = unique_temp_dir("fallback-success");
    let pid_log = fixture_dir.join("pids.log");
    let store = fallback_store(
        "test-fallback-success",
        &fixture_dir.join("mcp.json"),
    );
    let config = fallback_fixture_config(&fixture_dir, &pid_log, "error", "ok");
    store.add_service("fallbacking", config).await.expect("add service");
    let instance_id = ServiceInstanceKey::new("fallbacking", ScopeRef::Store).instance_id();

    store
        .connect_service(instance_id)
        .await
        .expect("the fallback successor must complete the connect");

    let pids = logged_pids(&pid_log);
    assert_eq!(
        pids.len(),
        2,
        "exactly one fallback: the rejected first process and its successor: {pids:?}"
    );
    let (rejected, successor) = (pids[0], pids[1]);
    assert!(
        wait_pid_gone(rejected, std::time::Duration::from_secs(3)).await,
        "the discover-rejecting process must be gone after its natural exit"
    );
    assert!(
        pid_alive(successor),
        "the fallback successor must still be running"
    );

    // The rejected process's exit observation lands shortly after its exit;
    // give the machinery time to (wrongly) act on it before reading state.
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    let state = store
        .service_state_entry(instance_id)
        .await
        .expect("state readable");
    assert_eq!(
        state.phase,
        mcpstore::state::RuntimePhase::Running,
        "the stale generation's exit report must not tear down the live successor: {state:?}"
    );
    assert!(
        state.failure.is_none(),
        "a live fallback successor records no failure: {state:?}"
    );

    store.disconnect_service(instance_id).await.ok();
    assert!(
        wait_pid_gone(successor, std::time::Duration::from_secs(3)).await,
        "the disconnect must kill the successor"
    );
    std::fs::remove_dir_all(fixture_dir).ok();
}

/// When even the fallback successor rejects `initialize`, the connect fails
/// with the structured handshake classification and NO process survives:
/// the rejected first process died naturally, the second is killed by the
/// failed connect's cleanup.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_failure_reports_incompatibility_and_leaves_no_process() {
    let fixture_dir = unique_temp_dir("fallback-failure");
    let pid_log = fixture_dir.join("pids.log");
    let store = fallback_store(
        "test-fallback-failure",
        &fixture_dir.join("mcp.json"),
    );
    let config = fallback_fixture_config(&fixture_dir, &pid_log, "error", "error");
    store.add_service("hopeless", config).await.expect("add service");
    let instance_id = ServiceInstanceKey::new("hopeless", ScopeRef::Store).instance_id();

    let error = store
        .connect_service(instance_id)
        .await
        .expect_err("both handshake attempts must fail the connect");
    assert!(
        matches!(error.code(), FailureCode::HandshakeIncompatible),
        "the fallback successor's initialize rejection is the surfaced failure: {error}"
    );

    let pids = logged_pids(&pid_log);
    assert_eq!(pids.len(), 2, "one rejected attempt + one fallback: {pids:?}");
    for pid in pids {
        assert!(
            wait_pid_gone(pid, std::time::Duration::from_secs(3)).await,
            "process {pid} survived a fully failed connect"
        );
    }
    std::fs::remove_dir_all(fixture_dir).ok();
}

/// Dropping the runtime mid-handshake must not leak the launch: the
/// termination owner is a plain OS thread, so the leader AND its wrapper
/// descendants die and get reaped with no runtime alive at all. The old
/// tokio-watcher design lost its only killer task with the runtime — the
/// wrapper's grandchildren survived as orphans.
#[test]
#[cfg(unix)]
fn destroying_the_runtime_mid_handshake_kills_the_whole_tree() {
    let fixture_dir = unique_temp_dir("runtime-destroy");
    std::fs::write(
        fixture_dir.join("tree.sh"),
        "#!/bin/sh\necho $$ > child.pid\nsleep 60 &\necho $! > grandchild.pid\nexec sleep 60\n",
    )
    .expect("write tree fixture script");
    let runtime = tokio::runtime::Runtime::new().expect("nested runtime");
    let store = runtime.block_on(async {
        let store = fallback_store("test-runtime-destroy", &fixture_dir.join("mcp.json"));
        let config = ServerConfig {
            command: Some("sh".to_string()),
            args: vec!["tree.sh".to_string()],
            transport: Some("stdio".to_string()),
            working_dir: Some(fixture_dir.display().to_string()),
            ..ServerConfig::default()
        };
        store.add_service("tree", config).await.expect("add service");
        store
    });
    let instance_id = ServiceInstanceKey::new("tree", ScopeRef::Store).instance_id();

    let connect = runtime.block_on(async {
        let store = store.clone();
        tokio::spawn(async move { store.connect_service(instance_id).await })
    });
    // Wait until the launch is live (pid files written), then destroy the
    // runtime while the handshake is parked forever.
    // Bounded wait that can only exit two ways: the identity file exists,
    // or the deadline passes and the test fails NOW — a missing identity
    // must never spin forever.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !fixture_dir.join("grandchild.pid").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the fixture tree never came up within 5s"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let leader = std::fs::read_to_string(fixture_dir.join("child.pid"))
        .expect("leader pid file must exist once the tree is up")
        .trim()
        .parse::<u32>()
        .expect("leader pid file holds a pid");
    let grandchild = std::fs::read_to_string(fixture_dir.join("grandchild.pid"))
        .expect("grandchild pid file must exist once the tree is up")
        .trim()
        .parse::<u32>()
        .expect("grandchild pid file holds a pid");
    assert!(pid_alive(leader) && pid_alive(grandchild), "the tree must be alive before the runtime drop");
    // The leader leads its own group and the wrapper's grandchild joined
    // it: group identity is part of the observed launch, and a later
    // group-kill claim is only provable against it.
    assert_eq!(
        pid_group(leader),
        pid_group(grandchild),
        "the wrapper's grandchild must sit in the leader's process group"
    );

    drop(connect);
    drop(runtime);

    // No runtime exists anymore; the kill and the reap must already be in
    // flight on the monitor thread. Both the leader and its descendant have
    // to disappear — an orphaned grandchild would sit in `sleep 60`.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
    while std::time::Instant::now() < deadline && (pid_alive(leader) || pid_alive(grandchild)) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        !pid_alive(leader),
        "the runtime died mid-handshake and the leader {leader} survived it"
    );
    assert!(
        !pid_alive(grandchild),
        "the runtime died mid-handshake and the wrapper's grandchild {grandchild} survived as an orphan"
    );
    std::fs::remove_dir_all(fixture_dir).ok();
}

/// The outer-observer host regression (P1-4.4): a SEPARATE host process runs
/// a connect that hits the hard budget against a process tree, prints one
/// marker, and exits immediately — no disconnect, no polling, no runtime
/// teardown. The outer observer confirms the host returned inside a small
/// multiple of the budget (an in-host wait-for-disposal design overshoots)
/// and that the whole tree is dead right after the host is gone: the boundary
/// must hand the termination to the launch owner and settle its receipt
/// BEFORE the budget return, because nothing survives the host to finish it.
#[tokio::test]
#[cfg(unix)]
async fn hard_timeout_host_exits_immediately_with_no_orphans() {
    const HOST_ROLE_ENV: &str = "MCPSTORE_RR_HOST_ROLE";
    if std::env::var(HOST_ROLE_ENV).as_deref() == Ok("hard-timeout") {
        // Host role: single-threaded runtime, one hard-timeout connect, one
        // marker, immediate exit.
        let fixture_dir = std::path::PathBuf::from(
            std::env::var("MCPSTORE_RR_HOST_DIR").expect("host fixture dir"),
        );
        let store = fallback_store("test-host-hard-timeout", &fixture_dir.join("mcp.json"));
        let config = ServerConfig {
            command: Some("sh".to_string()),
            args: vec!["tree.sh".to_string()],
            transport: Some("stdio".to_string()),
            working_dir: Some(fixture_dir.display().to_string()),
            ..ServerConfig::default()
        };
        store.add_service("hosttree", config).await.expect("add service");
        let instance_id = ServiceInstanceKey::new("hosttree", ScopeRef::Store).instance_id();
        let error = store
            .connect_service(instance_id)
            .await
            .expect_err("the parked tree must hit the host's hard budget");
        assert!(
            matches!(error.code(), FailureCode::ConnectionTimedOut)
                && error.to_string().contains("hard timeout"),
            "the host must see the budget timeout: {error}"
        );
        println!("HOST-BUDGET-RETURNED");
        return;
    }

    // Parent role: stage the fixture tree, then re-exec this test binary as
    // the host and observe it from outside.
    let fixture_dir = unique_temp_dir("host-hard-timeout");
    std::fs::write(
        fixture_dir.join("config.toml"),
        "[health_check]\nconnect_hard_timeout = 2\n",
    )
    .expect("write app config");
    std::fs::write(
        fixture_dir.join("tree.sh"),
        "#!/bin/sh\necho $$ > child.pid\nsleep 60 &\necho $! > grandchild.pid\nexec sleep 60\n",
    )
    .expect("write tree fixture script");

    let exe = std::env::current_exe().expect("test binary path");
    let mut host = Some(
        tokio::process::Command::new(exe)
            .args([
                "--exact",
                "--test-threads=1",
                "--nocapture",
                "hard_timeout_host_exits_immediately_with_no_orphans",
            ])
            .env(HOST_ROLE_ENV, "hard-timeout")
            .env(
                "MCPSTORE_RR_HOST_DIR",
                fixture_dir.display().to_string(),
            )
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn host process"),
    );
    let started = std::time::Instant::now();
    // The host must exit on its own shortly after the budget return. A
    // hung host is a finding, not a test that waits forever. The child
    // handle stays OWNED across the timeout: the pipes detach before the
    // wait (wait() borrows), so the deadline branch still holds a child
    // it can kill and reap — `take()` inside the future would empty the
    // slot and leave the timeout branch nothing to reclaim.
    let mut child = host.take().expect("host present");
    let mut stdout_pipe = child.stdout.take().expect("host stdout piped");
    let mut stderr_pipe = child.stderr.take().expect("host stderr piped");
    let status = match tokio::time::timeout(std::time::Duration::from_secs(20), child.wait())
        .await
    {
        Ok(status) => status.expect("host wait"),
        Err(_elapsed) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            panic!("the host never exited; the budget return must not be followed by an unbounded cleanup wait");
        }
    };
    use tokio::io::AsyncReadExt;
    let mut stdout_bytes = Vec::new();
    stdout_pipe
        .read_to_end(&mut stdout_bytes)
        .await
        .expect("host stdout drain");
    let mut stderr_bytes = Vec::new();
    stderr_pipe
        .read_to_end(&mut stderr_bytes)
        .await
        .expect("host stderr drain");
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
    assert!(
        status.success(),
        "the host failed: {}",
        String::from_utf8_lossy(&stderr_bytes)
    );
    assert!(
        stdout.contains("HOST-BUDGET-RETURNED"),
        "the host must print the marker before exiting: {stdout:?}"
    );
    // Budget 2s + tree startup + cleanup settle; an in-host design that
    // waits for disposals beyond the boundary overshoots this by seconds.
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "the host must exit right after the budget return, not after watching the cleanup: {elapsed:?}"
    );

    let leader: u32 = std::fs::read_to_string(fixture_dir.join("child.pid"))
        .expect("leader pid file")
        .trim()
        .parse()
        .expect("leader pid");
    let grandchild: u32 = std::fs::read_to_string(fixture_dir.join("grandchild.pid"))
        .expect("grandchild pid file")
        .trim()
        .parse()
        .expect("grandchild pid file holds a pid");
    // Same-group identity for this fixture is asserted in the live-tree
    // tests; here the tree is already reaped (the boundary settles before
    // the budget return), so only identity parseability and reap are checkable.
    // The host is gone; whatever it did not kill in the boundary is now an
    // orphan nobody will ever reap.
    assert!(
        wait_pid_gone(leader, std::time::Duration::from_secs(5)).await,
        "the host exited and its tree outlived it: leader {leader} is an orphan"
    );
    assert!(
        wait_pid_gone(grandchild, std::time::Duration::from_secs(5)).await,
        "the host exited and its tree outlived it: grandchild {grandchild} is an orphan"
    );
    std::fs::remove_dir_all(fixture_dir).ok();
}

/// The mixed lifecycle loop (P1-4.5): fallback rejections, hard-timeout
/// cancels and a clean success/disconnect repeat against one long-lived
/// store. After EVERY iteration, every process the iteration spawned must be
/// gone — a stability bar for the launch bookkeeping: each spawn gets exactly
/// one termination, and nothing lingers into the next round.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(unix)]
async fn mixed_lifecycle_repeats_leave_no_process_behind() {
    let fixture_dir = unique_temp_dir("mixed-lifecycle");
    let pid_log = fixture_dir.join("pids.log");
    std::fs::write(
        fixture_dir.join("config.toml"),
        "[health_check]\nconnect_hard_timeout = 3\n",
    )
    .expect("write app config");
    let store = fallback_store("test-mixed-lifecycle", &fixture_dir.join("mcp.json"));

    let mut spawn_offset = 0usize;

    // Two rounds of a fully rejected handshake fallback (two spawns each).
    for round in 0..2 {
        let name = format!("mixreject{round}");
        let config = fallback_fixture_config(&fixture_dir, &pid_log, "error", "error");
        store.add_service(&name, config).await.expect("add service");
        let instance_id = ServiceInstanceKey::new(&name, ScopeRef::Store).instance_id();
        let error = store
            .connect_service(instance_id)
            .await
            .expect_err("the doubly rejected fallback must fail the connect");
        assert!(
            matches!(error.code(), FailureCode::HandshakeIncompatible),
            "round {round}: {error}"
        );
        let pids = logged_pids(&pid_log);
        let fresh = &pids[spawn_offset..];
        assert_eq!(
            fresh.len(),
            2,
            "round {round}: one rejected process + one fallback successor: {fresh:?}"
        );
        spawn_offset = pids.len();
        for pid in fresh {
            assert!(
                wait_pid_gone(*pid, std::time::Duration::from_secs(3)).await,
                "round {round} left process {pid} behind"
            );
        }
    }

    // Two rounds of a tree launched then cancelled by the hard budget.
    std::fs::write(
        fixture_dir.join("tree.sh"),
        "#!/bin/sh\necho $$ > child.pid\nsleep 60 &\necho $! > grandchild.pid\nexec sleep 60\n",
    )
    .expect("write tree fixture script");
    for round in 0..2 {
        let name = format!("mixtree{round}");
        let config = ServerConfig {
            command: Some("sh".to_string()),
            args: vec!["tree.sh".to_string()],
            transport: Some("stdio".to_string()),
            working_dir: Some(fixture_dir.display().to_string()),
            ..ServerConfig::default()
        };
        store.add_service(&name, config).await.expect("add service");
        let instance_id = ServiceInstanceKey::new(&name, ScopeRef::Store).instance_id();
        let error = store
            .connect_service(instance_id)
            .await
            .expect_err("the parked tree must hit the hard budget");
        assert!(
            matches!(error.code(), FailureCode::ConnectionTimedOut)
                && error.to_string().contains("hard timeout"),
            "tree round {round}: {error}"
        );
        let leader: u32 = std::fs::read_to_string(fixture_dir.join("child.pid"))
            .expect("leader pid file")
            .trim()
            .parse()
            .expect("leader pid");
        let grandchild: u32 = std::fs::read_to_string(fixture_dir.join("grandchild.pid"))
            .expect("grandchild pid file")
            .trim()
            .parse()
            .expect("grandchild pid");
        assert!(
            wait_pid_gone(leader, std::time::Duration::from_secs(5)).await,
            "tree round {round} left the leader {leader} behind"
        );
        assert!(
            wait_pid_gone(grandchild, std::time::Duration::from_secs(5)).await,
            "tree round {round} left the grandchild {grandchild} behind"
        );
    }

    // One clean success, then an explicit disconnect retires the process.
    let config = fallback_fixture_config(&fixture_dir, &pid_log, "ok", "ok");
    store.add_service("mixok", config).await.expect("add service");
    let instance_id = ServiceInstanceKey::new("mixok", ScopeRef::Store).instance_id();
    store
        .connect_service(instance_id)
        .await
        .expect("the clean connect must succeed");
    let state = store
        .service_state_entry(instance_id)
        .await
        .expect("state readable");
    assert_eq!(
        state.phase,
        mcpstore::state::RuntimePhase::Running,
        "the clean connect must end Running: {state:?}"
    );
    let pids = logged_pids(&pid_log);
    let successor = pids[spawn_offset..]
        .last()
        .copied()
        .expect("the success spawn logged its pid");
    store.disconnect_service(instance_id).await.expect("disconnect");
    assert!(
        wait_pid_gone(successor, std::time::Duration::from_secs(3)).await,
        "the disconnect must retire the clean connection's process {successor}"
    );
    std::fs::remove_dir_all(fixture_dir).ok();
}
