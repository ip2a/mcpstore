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

/// One `ps` observation of a pid, in a shape callers must inspect: `Live`,
/// `Zombie` (terminated, reap pending — the kill landed but the pid slot
/// still exists) and `Gone` (ps exited 1 with no output while an identical
/// self-probe proved the query form works). Any other shape PANICS: a
/// broken query reading as "gone" would fake every liveness assertion in
/// the suite.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProcState {
    Live(String),
    Zombie,
    Gone,
}

fn pid_state(pid: u32) -> ProcState {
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
        if stat.starts_with('Z') {
            ProcState::Zombie
        } else {
            ProcState::Live(stat)
        }
    } else {
        // Only exit 1 with empty stdout is what an unknown pid looks like —
        // and even that must be corroborated by re-running the IDENTICAL
        // invocation against this process (known live): if the self-probe
        // fails too, the query form is broken — panic. Any other exit code
        // is the observer misbehaving, never an exit.
        let probe = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &std::process::id().to_string()])
            .output()
            .expect("the ps query itself must work for liveness to be observable");
        let probe_stat = String::from_utf8_lossy(&probe.stdout).trim().to_string();
        assert!(
            probe.status.success() && !probe_stat.is_empty(),
            "ps -p {pid} failed (exit {:?}, stderr {:?}) and the self-probe failed too (exit {:?}, stderr {:?}): the query form itself is broken",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr),
            probe.status.code(),
            String::from_utf8_lossy(&probe.stderr),
        );
        let code = output.status.code().unwrap_or(-1);
        assert!(
            code == 1 && stat.is_empty(),
            "ps -p {pid} misbehaved (exit {code}, output {stat:?}): {}",
            String::from_utf8_lossy(&output.stderr)
        );
        ProcState::Gone
    }
}

fn pid_alive(pid: u32) -> bool {
    !matches!(pid_state(pid), ProcState::Zombie | ProcState::Gone)
}

/// Count of open descriptors in THIS process (procfs where present, /dev/fd
/// elsewhere): the lifecycle loop's fd leak bar. Self-consistent — the
/// baseline and the final count pay the same read_dir overhead.
fn open_fd_count() -> usize {
    let dir = if std::path::Path::new("/proc/self/fd").is_dir() {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    // An observation that silently reads as zero turns the leak bar into
    // "no growth" for free — the probe must fail loudly instead.
    let mut count = 0usize;
    for entry in std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("open-fd observation failed: {error}"))
    {
        match entry {
            Ok(_) => count += 1,
            Err(error) => panic!("open-fd observation failed on a directory entry: {error}"),
        }
    }
    count
}

/// OS thread count of THIS process: /proc on Linux, `ps -M` elsewhere
/// (one line per thread behind the header). The lifecycle loop's thread
/// leak bar — every iteration spawns monitor threads that must retire.
fn thread_count() -> usize {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status")
            .unwrap_or_else(|error| panic!("thread observation failed to read /proc: {error}"));
        status
            .lines()
            .find(|line| line.starts_with("Threads:"))
            .and_then(|line| line["Threads:".len()..].trim().parse().ok())
            .unwrap_or_else(|| {
                panic!("thread observation failed: no parsable Threads: line in /proc/self/status")
            })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let output = std::process::Command::new("ps")
            .args(["-M", "-p", &std::process::id().to_string()])
            .output()
            .expect("ps -M must work for the thread baseline");
        assert!(
            output.status.success(),
            "ps -M failed for the thread observation (exit {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let threads = String::from_utf8_lossy(&output.stdout)
            .lines()
            .count()
            .saturating_sub(1);
        assert!(
            threads > 0,
            "ps -M reported no threads for a live process — the observation is blind, not leak-free"
        );
        threads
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
        // Same-host identity evidence: a watcher on the host's own runtime
        // records the tree alive — leader AND inner grandchild — plus their
        // shared group pair, while the connect is still parked. Identity
        // observed only by the outer observer would prove nothing about
        // what the host itself launched.
        let observed: std::sync::Arc<std::sync::Mutex<Option<(u32, u32, u32)>>> =
            std::sync::Arc::default();
        let watcher = {
            let observed = observed.clone();
            let fixture_dir = fixture_dir.clone();
            tokio::spawn(async move {
                let read = |name: &str| -> Option<u32> {
                    std::fs::read_to_string(fixture_dir.join(name))
                        .ok()
                        .and_then(|text| text.trim().parse().ok())
                };
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                let (leader, grandchild) = loop {
                    match (read("child.pid"), read("grandchild.pid")) {
                        (Some(leader), Some(grandchild)) => break (leader, grandchild),
                        _ if std::time::Instant::now() >= deadline => {
                            // The observation stays None and the
                            // post-connect assert below fails loud.
                            return;
                        }
                        _ => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
                    }
                };
                let group = pid_group(leader);
                assert_eq!(
                    group,
                    pid_group(grandchild),
                    "the fixture tree must be one process group"
                );
                assert!(
                    pid_alive(leader) && pid_alive(grandchild),
                    "the tree must be alive when the host first observes it"
                );
                *observed.lock().unwrap() = Some((leader, grandchild, group));
            })
        };
        let error = store
            .connect_service(instance_id)
            .await
            .expect_err("the parked tree must hit the host's hard budget");
        assert!(
            matches!(error.code(), FailureCode::ConnectionTimedOut)
                && error.to_string().contains("hard timeout"),
            "the host must see the budget timeout: {error}"
        );
        watcher.abort();
        let (leader, grandchild, group) = observed
            .lock()
            .unwrap()
            .expect("the host must have observed its own tree alive and one-group before the budget return");
        println!("HOST-BUDGET-RETURNED leader={leader} grandchild={grandchild} group={group}");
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
    // Cross-check the identity the host observed against the files the
    // parent reads: a mismatch means one side is looking at a different
    // tree, and every conclusion drawn from these pids is void. The test
    // harness interleaves the marker after its progress dots, so the
    // payload is sliced from the marker itself, not matched as a line.
    let marker = stdout
        .lines()
        .find_map(|line| line.split("HOST-BUDGET-RETURNED").nth(1))
        .unwrap_or_else(|| panic!("the host printed its identity marker: {stdout:?}"))
        .trim()
        .to_string();
    let marker_pid = |key: &str| -> u32 {
        marker
            .split_whitespace()
            .find_map(|part| part.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("marker missing {key}: {marker}"))
            .parse()
            .expect("marker pid is a number")
    };
    assert_eq!(marker_pid("leader"), leader, "host and parent must agree on the leader");
    assert_eq!(
        marker_pid("grandchild"),
        grandchild,
        "host and parent must agree on the inner grandchild"
    );
    // First sample promptly after the host is gone: neither pid may still
    // be live — the boundary settles disposals before the budget return,
    // so by host exit the kill has already landed.
    let first_sample = std::time::Instant::now();
    loop {
        if !pid_alive(leader) && !pid_alive(grandchild) {
            break;
        }
        assert!(
            first_sample.elapsed() < std::time::Duration::from_secs(1),
            "the tree must not survive its host: leader {leader}, grandchild {grandchild}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // The host is gone — nothing it left behind will ever be reaped by it:
    // both pids must reach the fully-reaped state, not linger as zombies.
    let reap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if pid_state(leader) == ProcState::Gone && pid_state(grandchild) == ProcState::Gone {
            break;
        }
        assert!(
            std::time::Instant::now() < reap_deadline,
            "leader {leader} / grandchild {grandchild} never reached the fully-reaped state (leader {:?}, grandchild {:?})",
            pid_state(leader),
            pid_state(grandchild)
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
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

    // Resource baselines for the leak bar: each iteration spawns monitor
    // threads and pipes that must be fully released before the next round.
    let fd_baseline = open_fd_count();
    let thread_baseline = thread_count();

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
    // Per-launch receipt: every spawn the iterations made is accounted
    // exactly once — a repeated pid means double-spawn bookkeeping or a
    // recycled slot nobody tracked.
    let all_pids = logged_pids(&pid_log);
    let mut seen = std::collections::HashSet::new();
    for pid in &all_pids {
        assert!(
            seen.insert(*pid),
            "pid {pid} was logged more than once: {all_pids:?}"
        );
    }
    // The iterations released their descriptors and threads: no upward
    // creep across the seven rounds (2 reject + 2 timeout + success...).
    let fds_now = open_fd_count();
    assert!(
        fds_now <= fd_baseline + 4,
        "open descriptors crept up across the lifecycle loop: baseline {fd_baseline}, now {fds_now}"
    );
    let threads_now = thread_count();
    assert!(
        threads_now <= thread_baseline + 2,
        "threads crept up across the lifecycle loop: baseline {thread_baseline}, now {threads_now}"
    );
    std::fs::remove_dir_all(fixture_dir).ok();
}

/// The observer must name a zombie as a zombie: between the kill landing
/// and the reap the pid slot still exists, and an observer that folds that
/// state into "gone" (or into "alive") hides which side of the termination
/// a reading comes from.
#[test]
#[cfg(unix)]
fn ps_observer_names_a_zombie_distinctly() {
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn the sleeper");
    let pid = child.id();
    child.kill().expect("kill the sleeper");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if pid_state(pid) == ProcState::Zombie {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the killed sleeper never showed as a zombie (state {:?})",
            pid_state(pid)
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let status = child.wait().expect("reap the sleeper");
    assert!(!status.success(), "the sleeper died by the kill");
    assert_eq!(
        pid_state(pid),
        ProcState::Gone,
        "after the reap the pid must read Gone, distinctly not a zombie"
    );
}

/// A misbehaving ps must never read as an exit: with a shim earlier in PATH
/// answering the target's query with exit 42 (empty stdout) while staying
/// real for the observer's own self-probe, pid_state must panic — never
/// return Gone. The inner role lets the panic happen: its failure (and the
/// message naming the misbehaving exit) IS the assertion, read back by the
/// outer role like the hard-timeout host above.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(unix)]
async fn ps_observer_refuses_a_misbehaving_ps() {
    const ROLE_ENV: &str = "MCPSTORE_PS_SHIM_ROLE";
    if std::env::var(ROLE_ENV).is_ok() {
        let target: u32 = std::env::var("MCPSTORE_PS_SHIM_TARGET")
            .expect("shim target pid")
            .parse()
            .expect("target pid is a number");
        let _ = pid_state(target);
        panic!("the misbehaving ps was accepted as an observation");
    }
    let shim_dir = unique_temp_dir("ps-shim");
    let shim = shim_dir.join("ps");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"-o\" ] && [ \"$2\" = \"stat=\" ] && [ \"$3\" = \"-p\" ] && [ \"$4\" = \"$MCPSTORE_PS_SHIM_TARGET\" ]; then\n  exit 42\nfi\nexec /bin/ps \"$@\"\n"
        ),
    )
    .expect("write the ps shim");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
        .expect("make the shim executable");
    let path = {
        let current = std::env::var("PATH").unwrap_or_default();
        format!("{}:{}", shim_dir.display(), current)
    };
    let exe = std::env::current_exe().expect("test binary path");
    let mut inner = tokio::process::Command::new(exe)
        .args([
            "--exact",
            "--test-threads=1",
            "--nocapture",
            "ps_observer_refuses_a_misbehaving_ps",
        ])
        .env(ROLE_ENV, "inner")
        .env("MCPSTORE_PS_SHIM_TARGET", std::process::id().to_string())
        .env("PATH", &path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the inner role");
    let mut stderr_pipe = inner.stderr.take().expect("inner stderr piped");
    use tokio::io::AsyncReadExt;
    // Drain WHILE waiting: draining after wait() races the pipe teardown
    // and can lose the very message the assertions below need.
    let (status, stderr_bytes) = tokio::join!(
        async {
            tokio::time::timeout(std::time::Duration::from_secs(20), inner.wait())
                .await
                .expect("the inner role must exit quickly")
                .expect("inner wait")
        },
        async {
            let mut bytes = Vec::new();
            stderr_pipe
                .read_to_end(&mut bytes)
                .await
                .expect("stderr drain");
            bytes
        }
    );
    let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();
    assert!(
        !status.success(),
        "the inner role must fail (its panic is the assertion), stderr: {stderr}"
    );
    assert!(
        stderr.contains("misbehaved (exit 42"),
        "the observer must name the misbehaving exit as such, never read it as gone: {stderr}"
    );
    assert!(
        !stderr.contains("accepted as an observation"),
        "a non-1 ps failure leaked through as an observation: {stderr}"
    );
    std::fs::remove_dir_all(shim_dir).ok();
}

/// The resource observations must actually see this process: an
/// observation that folds its failures to zero reads as "no threads, no
/// descriptors" and turns the leak bars into a free pass. Three live
/// threads and this process's own descriptors must show up in the
/// counts, every time.
#[test]
fn resource_observations_must_see_the_process() {
    let handles: Vec<_> = (0..3)
        .map(|_| {
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(800));
            })
        })
        .collect();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut observed = false;
    while std::time::Instant::now() < deadline {
        if thread_count() >= 4 {
            observed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let fds = open_fd_count();
    for handle in handles {
        handle.join().unwrap();
    }
    assert!(
        observed,
        "the thread observation never counted the 3 live threads it was shown"
    );
    assert!(
        fds > 3,
        "the open-fd observation returned {fds} for a live process with stdio and runtime descriptors"
    );
}
