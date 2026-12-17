use std::collections::VecDeque;
use std::fmt::Display;
use std::io;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::task::{Context, Poll};
use std::time::Instant;

use crate::config::ServerConfig;
use crate::error::{Error, FailureCode};
use crate::health::supervisor::InstanceSupervisor;
use crate::identity::InstanceId;
use crate::store::CoreStdioStderrOptions;
use crate::telemetry::FrameTelemetry;
use crate::transport::client::McpClient;
use crate::transport::handler::McpStoreClientHandler;
use crate::transport::telemetry_transport::TelemetryTransport;

use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::RoleClient;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader, ReadBuf};

type StdioTransport = AsyncRwTransport<
    RoleClient,
    ObservedStdout<tokio::process::ChildStdout>,
    tokio::process::ChildStdin,
>;

const MAX_OBSERVED_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Transparent stdout reader that timestamps the first byte of each JSON-RPC line.
struct ObservedStdout<R> {
    inner: R,
    instance_id: String,
    line: Vec<u8>,
    line_started: Option<Instant>,
    discarding: bool,
}

impl<R> ObservedStdout<R> {
    fn new(inner: R, instance_id: InstanceId) -> Self {
        Self {
            inner,
            instance_id: instance_id.to_string(),
            line: Vec::new(),
            line_started: None,
            discarding: false,
        }
    }

    fn observe_bytes(&mut self, bytes: &[u8], arrived: Instant) {
        let mut start = 0;
        for (index, byte) in bytes.iter().enumerate() {
            if !self.discarding && self.line_started.is_none() {
                self.line_started = Some(arrived);
            }
            if *byte != b'\n' {
                continue;
            }
            if !self.discarding {
                self.line.extend_from_slice(&bytes[start..index]);
                if self.line.len() <= MAX_OBSERVED_LINE_BYTES {
                    if let (Ok(envelope), Some(first_byte)) = (
                        serde_json::from_slice::<serde_json::Value>(&self.line),
                        self.line_started,
                    ) {
                        if envelope.get("method").is_none()
                            && (envelope.get("result").is_some() || envelope.get("error").is_some())
                        {
                            if let Some(id) = envelope.get("id").map(|value| match value {
                                serde_json::Value::String(id) => id.clone(),
                                other => other.to_string(),
                            }) {
                                crate::telemetry::mark_stdio_response(
                                    &self.instance_id,
                                    &id,
                                    first_byte,
                                );
                            }
                        }
                    }
                }
            }
            self.line.clear();
            self.line_started = None;
            self.discarding = false;
            start = index + 1;
        }
        if start < bytes.len() && !self.discarding {
            let tail = &bytes[start..];
            if self.line.len().saturating_add(tail.len()) > MAX_OBSERVED_LINE_BYTES {
                self.line.clear();
                self.line_started = None;
                self.discarding = true;
            } else {
                self.line.extend_from_slice(tail);
            }
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for ObservedStdout<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let filled = buf.filled().len();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let arrived = Instant::now();
                self.observe_bytes(&buf.filled()[filled..], arrived);
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

/// Why a running child must die. The watcher suppresses the process-exit
/// health observation for every requested termination: an exit caused by a
/// cancel or shutdown belongs to that decision, never to the recovery
/// machinery.
#[derive(Clone, Copy, Debug)]
enum Termination {
    /// Explicit disconnect / client shutdown.
    Shutdown,
    /// Failed or cancelled connect.
    Cancel,
}

pub(super) struct StdioProcess {
    /// PID captured at spawn, before `child` moves into the wait task. None
    /// only if the OS already reaped it before we read the id.
    pid: Option<u32>,
    exited: Arc<AtomicBool>,
    /// Termination request to the watcher task — the only entity that ever
    /// signals the process. Consumed exactly once; `None` after shutdown.
    terminate: Option<tokio::sync::oneshot::Sender<Termination>>,
}

impl StdioProcess {
    /// PID of the spawned service process (resource sampling, diagnostics).
    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub(super) fn is_running(&self) -> bool {
        !self.exited.load(Ordering::Acquire)
    }

    pub(super) async fn shutdown(mut self) {
        if let Some(sender) = self.terminate.take() {
            let _ = sender.send(Termination::Shutdown);
        }
        // A disconnect must answer only after the process is really gone:
        // the watcher kills and reaps on request, wait for it (bounded — a
        // wedged child cannot hang the caller).
        await_exit(&self.exited, std::time::Duration::from_secs(2)).await;
    }
}

/// Kill what is left of the child's process group after the leader exited
/// and was reaped. The group id equals the leader's pid and stays reserved
/// while any member lives, so a successful probe means members of our
/// launch (wrapper-script descendants) are still there. Probing right
/// before the kill keeps an already-empty group — its id only reusable
/// after pid wrap-around — from being signaled.
#[cfg(unix)]
fn kill_leftover_process_group(pid: u32) {
    let pgid = pid as libc::pid_t;
    let probe = unsafe { libc::kill(-pgid, 0) };
    if probe == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    }
}

/// Terminate the whole process tree of a child this task still owns (has
/// spawned but not yet reaped). The child led its own process group, so
/// `-pid` reaches every descendant the launch created; the direct pid is
/// signaled too in case the group kill failed or the child already left
/// its group. Only the watcher task — which holds the unreaped child and
/// is therefore the pid's authoritative owner — calls this.
#[cfg(unix)]
fn kill_process_tree(pid: u32) {
    let pid = pid as libc::pid_t;
    unsafe { libc::kill(-pid, libc::SIGKILL) };
    unsafe { libc::kill(pid, libc::SIGKILL) };
}

/// Bounded wait for the watcher task to confirm the child exited.
async fn await_exit(exited: &AtomicBool, cap: std::time::Duration) {
    let deadline = std::time::Instant::now() + cap;
    while !exited.load(Ordering::Acquire) {
        if std::time::Instant::now() >= deadline {
            tracing::debug!("stdio child did not exit within {cap:?}; giving up the reap wait");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Armed across the connect span. The child has exactly one owner at every
/// moment: the guard itself before the watcher task exists (pipe extraction
/// can still fail with `?`), then the watcher task. Signaling has one owner
/// too: the guard never sends signals by numeric pid — termination requests
/// go through the watcher channel, and a request is only honored while the
/// child is unreaped, so no path can signal a pid the watcher already
/// reaped.
struct SpawnGuard {
    exited: Arc<AtomicBool>,
    /// `Some` until the child moves into the watcher task.
    child: Option<tokio::process::Child>,
    /// Watcher termination trigger. `None` until the watcher exists.
    terminate: Option<tokio::sync::oneshot::Sender<Termination>>,
    armed: bool,
}

impl SpawnGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Full termination for a failed connect or a shutdown: hand the reason
    /// to the watcher — the single owner that signals and reaps — then
    /// bounded-await its exit confirmation. Consumes the guard so its
    /// `Drop` stays silent.
    async fn terminate(mut self, reason: Termination, exited: &AtomicBool) {
        self.armed = false;
        if let Some(sender) = self.terminate.take() {
            let _ = sender.send(reason);
        }
        await_exit(exited, std::time::Duration::from_secs(2)).await;
    }
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(mut child) = self.child.take() {
            // The watcher does not exist yet: the guard still owns the child
            // (a pipe-extraction failure). Kill it here — `start_kill` works
            // on every platform — and reap it off the hot path.
            child.start_kill().ok();
            let exited = Arc::clone(&self.exited);
            tokio::spawn(async move {
                let _ = child.wait().await;
                exited.store(true, Ordering::Release);
            });
            return;
        }
        // The watcher owns the child: hand it a cancellation. Fire-and-forget
        // — Drop cannot await — and the watcher suppresses the process-exit
        // observation for a requested exit.
        if let Some(sender) = self.terminate.take() {
            let _ = sender.send(Termination::Cancel);
        }
    }
}

pub(super) async fn connect(
    name: &str,
    config: &ServerConfig,
    handler: McpStoreClientHandler,
    instance_id: InstanceId,
    connection_epoch: u64,
    supervisor: Option<Arc<InstanceSupervisor>>,
    frame_telemetry: Option<Arc<dyn FrameTelemetry>>,
    capture_frame_payload: bool,
    stderr_options: CoreStdioStderrOptions,
) -> crate::error::Result<(McpClient, StdioProcess)> {
    let command = config.command.as_deref().ok_or_else(|| {
        Error::new(
            FailureCode::ConnectionUnsupported,
            format!("Service {name} missing command field"),
        )
    })?;

    // Lifecycle-mode validation runs BEFORE the spawn: a config-invalid
    // combination (e.g. initialize mode pinned to a version without an
    // initialize handshake) must fail with no process ever started.
    let lifecycle_mode =
        crate::transport::client_lifecycle_mode(config.handshake_mode(), config.protocol_version())
            .map_err(|message| {
            crate::error::Error::new(crate::error::FailureCode::ConfigInvalid, message)
        })?;

    let mut cmd = tokio::process::Command::new(command);
    cmd.args(&config.args);
    for (key, value) in &config.env {
        cmd.env(key, value);
    }
    if let Some(working_dir) = &config.working_dir {
        cmd.current_dir(working_dir);
    }
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // The child leads its own process group, so every descendant a wrapper
    // script forks joins a group this launch exclusively owns and
    // `kill_process_tree` can reap the whole tree. `kill_on_drop` is the
    // handle-level backstop: no code path can drop the last Child handle
    // without terminating the process.
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.kill_on_drop(true);

    let child = cmd.spawn().map_err(|err| {
        Error::new(
            FailureCode::ConnectionSpawnFailed,
            format!("Failed to spawn child process: {err}"),
        )
        .with_source(err)
    })?;
    let child_pid = child.id();
    let exited = Arc::new(AtomicBool::new(false));
    let mut guard = SpawnGuard {
        exited: Arc::clone(&exited),
        child: Some(child),
        terminate: None,
        armed: true,
    };
    let stdout = guard
        .child
        .as_mut()
        .expect("child stays in the guard until the watcher exists")
        .stdout
        .take()
        .ok_or_else(|| {
            Error::new(
                FailureCode::ConnectionSpawnFailed,
                format!("stdio child for {name} has no stdout"),
            )
        })?;
    let stdin = guard
        .child
        .as_mut()
        .expect("child stays in the guard until the watcher exists")
        .stdin
        .take()
        .ok_or_else(|| {
            Error::new(
                FailureCode::ConnectionSpawnFailed,
                format!("stdio child for {name} has no stdin"),
            )
        })?;
    let stderr = guard
        .child
        .as_mut()
        .expect("child stays in the guard until the watcher exists")
        .stderr
        .take();

    // Always drain the piped stderr, even when capture is disabled; otherwise
    // a noisy child can block on a full OS pipe before completing the handshake.
    let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let capture_stderr = stderr_options.enabled;
    let tail_lines = stderr_options.tail_lines;
    let forward_to_runtime_log = stderr_options.forward_to_runtime_log;
    if let Some(stderr) = stderr {
        let tail = Arc::clone(&stderr_tail);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => break, // EOF — child closed stderr
                    Ok(_) => {
                        if !capture_stderr {
                            continue;
                        }
                        let trimmed = line.trim_end();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if forward_to_runtime_log {
                            tracing::debug!(
                                target: "mcpstore::transport::stdio::stderr",
                                "{trimmed}"
                            );
                        }
                        if tail_lines == 0 {
                            continue;
                        }
                        let mut guard = match tail.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        if guard.len() >= tail_lines {
                            guard.pop_front();
                        }
                        guard.push_back(trimmed.to_string());
                    }
                    Err(error) => {
                        if capture_stderr {
                            tracing::debug!("stdio stderr read failed: {error}");
                        }
                        break;
                    }
                }
            }
        });
    }

    let exited_signal = Arc::clone(&exited);
    let (terminate_sender, mut terminate_receiver) = tokio::sync::oneshot::channel();
    // From here on the watcher task is the child's single owner AND the
    // only entity that signals it: every termination arrives as a request,
    // honored only while the child is unreaped, so no path can signal a
    // pid that was already reaped (and possibly reused).
    let mut child = guard.child.take().expect("child stays in the guard until the watcher exists");
    let watcher_pid = child_pid;
    let watcher_supervisor = supervisor;
    tokio::spawn(async move {
        let requested = tokio::select! {
            result = child.wait() => {
                if let Err(error) = result {
                    tracing::warn!("stdio child wait failed: {error}");
                }
                false
            }
            _reason = &mut terminate_receiver => true,
        };
        if requested {
            // Requested exit: the tree kill first (wrapper descendants die
            // with the launch), then the direct kill and the reap.
            #[cfg(unix)]
            if let Some(pid) = watcher_pid {
                kill_process_tree(pid);
            }
            if let Err(error) = child.kill().await {
                tracing::debug!("stdio child kill failed during shutdown: {error}");
            }
            let _ = child.wait().await;
        } else {
            // Natural exit, reaped above. Wrapper descendants may outlive
            // the leader: while our group id is still fresh, kill whatever
            // is left of it (probe first — an empty group is never signaled).
            #[cfg(unix)]
            if let Some(pid) = watcher_pid {
                kill_leftover_process_group(pid);
            }
            #[cfg(not(unix))]
            let _ = watcher_pid;
        }
        exited_signal.store(true, Ordering::Release);
        // Only a natural exit reaches the health machinery: a requested
        // exit belongs to the cancel/shutdown that caused it, and the
        // observation carries the connection generation so a report from
        // a replaced connection is dropped instead of tearing down its
        // successor.
        if !requested {
            if let Some(supervisor) = watcher_supervisor {
                let observed_at = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
                let observation = crate::health::state_machine::HealthObservation {
                    observed_at,
                    kind: crate::health::state_machine::ObservationKind::ProcessExit,
                    succeeded: false,
                    latency_ms: None,
                    connection_epoch: Some(connection_epoch),
                };
                let _ = supervisor
                    .observe_and_commit(instance_id, observation)
                    .await;
                // Transition persistence and recovery actions are handled by the
                // supervisor's single observation path.
            }
        }
    });
    guard.terminate = Some(terminate_sender);

    let stdout = ObservedStdout::new(stdout, instance_id);
    let transport = StdioTransport::new_client(stdout, stdin);
    let transport = TelemetryTransport::wrap(
        transport,
        frame_telemetry,
        capture_frame_payload,
        instance_id,
        name.to_string(),
        "stdio",
    );
    let client = match rmcp::service::serve_client_with_lifecycle(
        handler,
        transport,
        lifecycle_mode,
    )
    .await
    {
        Ok(client) => {
            guard.disarm();
            client
        }
        Err(err) => {
            // Give the child a moment to flush stderr before we snapshot it.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let tail: Vec<String> = match stderr_tail.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            }
            .iter()
            .cloned()
            .collect();
            let child_exited = exited.load(Ordering::Acquire);
            let error_tail: &[String] = if stderr_options.include_in_error {
                &tail
            } else {
                &[]
            };
            let detail = format_stdio_connect_failure(&err, error_tail, child_exited);
            // Keep the full stderr in the log so it is diagnosable even when
            // the user-facing message is trimmed to the cause line.
            if stderr_options.forward_to_runtime_log && !tail.is_empty() {
                tracing::warn!(
                    target: "mcpstore::transport::stdio::stderr",
                    instance_id = %instance_id,
                    "child stderr on connect failure:\n{}",
                    tail.join("\n")
                );
            }
            // Preserve rmcp's structured classification (fallback-eligible
            // handshake codes survive); swap only the message for the
            // user-facing detail with the child's stderr tail.
            let classified = crate::transport::handshake_error(config.handshake_mode(), err);
            // A failed connect must not leave the service process tree behind:
            // one termination request kills and reaps before the error
            // surfaces, whether the handshake failed on a live process or the
            // child crashed on its own.
            guard.terminate(Termination::Cancel, &exited).await;
            return Err(
                Error::new(classified.code(), detail).with_context(classified.context().clone())
            );
        }
    };

    // The disarmed guard drops silently; the termination channel moves to the
    // live client's process handle (dropping it would read as a shutdown).
    let shutdown = guard.terminate.take();
    Ok((
        client,
        StdioProcess {
            pid: child_pid,
            exited,
            terminate: shutdown,
        },
    ))
}

/// Build a user-facing message for a stdio connect failure, distinguishing a
/// child that crashed during startup (never reached the MCP handshake) from a
/// genuine protocol/handshake error on a live process.
fn format_stdio_connect_failure(
    handshake_error: &impl Display,
    stderr_tail: &[String],
    child_exited: bool,
) -> String {
    if child_exited {
        // The process died before (or while) starting — this is a server-side
        // startup failure, not an MCP protocol issue. Surface the likely cause
        // instead of the misleading "handshake failed" framing.
        return match extract_startup_cause(stderr_tail) {
            Some(cause) => format!(
                "service process exited during startup and never reached the MCP \
                 handshake.\n  cause: {cause}\n  hint: this is usually a \
                 server-side problem — a dependency/import error (e.g. an \
                 incompatible MCP SDK version), a missing binary, or an invalid \
                 command. Full stderr is in the log file."
            ),
            None => format!(
                "service process exited during startup and never reached the MCP \
                 handshake; no stderr output was captured.\n  hint: verify the \
                 command and arguments are correct and that the service can start \
                 on its own."
            ),
        };
    }

    // Process is still alive — a real handshake/protocol failure.
    let mut detail = format!("MCP handshake failed: {handshake_error}");
    if !stderr_tail.is_empty() {
        detail.push_str("\n  child stderr (last lines):\n    ");
        detail.push_str(&stderr_tail.join("\n    "));
    } else {
        detail.push_str("\n  (child process produced no stderr output)");
    }
    detail
}

/// Pull the most likely cause line out of a crashed child's stderr.
///
/// Filters out installer noise (uv/pip progress lines) and Python traceback
/// scaffolding (`Traceback ...`, `File "..."`, ...), returning the final
/// exception line — e.g. `ImportError: cannot import name 'McpError' ...`.
fn extract_startup_cause(lines: &[String]) -> Option<String> {
    let is_noise = |line: &str| {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return true;
        }
        matches!(
            trimmed,
            "Traceback (most recent call last):"
                | "The above exception was the direct cause of the following exception:"
                | "During handling of the above exception, another exception occurred:"
                | "^"
                | "{"
                | "}"
        ) || trimmed.starts_with("File \"")
            // Python: uv/pip installer output.
            || trimmed.starts_with("Installed ")
            || trimmed.starts_with("Audited ")
            || trimmed.starts_with("Resolved ")
            || trimmed.starts_with("Downloading")
            || trimmed.starts_with("Using cached")
            || trimmed.starts_with("Preparing ")
            || trimmed.starts_with("Building ")
            || trimmed.starts_with("Collecting ")
            // Node.js / JS: version banner, stack frames, crash scaffolding.
            || trimmed.starts_with("Node.js v")
            || trimmed.starts_with("node:")
            || trimmed.starts_with("throw ")
            || trimmed.starts_with("at ")
            || trimmed.starts_with("code:")
    };

    // Prefer a headline line that carries the error type/code and its message
    // (e.g. "Error: ...", "Error [ERR_FOO]: ...", "ImportError: ..."). This
    // matters for runtimes whose stderr does not end on the error line —
    // Node.js prints a stack and a "Node.js vX" banner after it.
    let is_error_headline = |line: &str| {
        let trimmed = line.trim();
        trimmed.contains("Error:")
            || trimmed.contains("Exception:")
            || trimmed.contains(" ERR_")
            || trimmed.contains("[ERR_")
    };

    lines
        .iter()
        .rev()
        .find(|line| !is_noise(line) && is_error_headline(line))
        .cloned()
        .or_else(|| lines.iter().rev().find(|line| !is_noise(line)).cloned())
}

#[cfg(test)]
mod tests {
    use super::{extract_startup_cause, ObservedStdout};
    use crate::identity::InstanceId;
    use crate::store::{CoreDiagnosticsOptions, CoreStdioStderrOptions};
    use crate::telemetry::{bind_jsonrpc_trace, CallTrace};
    use crate::{ScopeRef, ServiceInstanceKey};
    use std::time::Instant;

    #[cfg(unix)]
    async fn connect_failure_with_stderr(
        script: &str,
        stderr_options: CoreStdioStderrOptions,
    ) -> crate::Error {
        use crate::config::ServerConfig;
        use crate::events::EventBus;
        use crate::registry::ServiceRegistry;
        use crate::transport::handler::McpStoreClientHandler;

        let instance_id = instance();
        let config = ServerConfig {
            command: Some("/bin/sh".to_string()),
            args: vec!["-c".to_string(), script.to_string()],
            ..ServerConfig::default()
        };
        let handler =
            McpStoreClientHandler::new(instance_id, ServiceRegistry::new(), EventBus::new());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::connect(
                "stdio-stderr-test",
                &config,
                handler,
                instance_id,
                1,
                None,
                None,
                true,
                stderr_options,
            ),
        )
        .await
        .expect("child stderr pipe must keep draining");
        match result {
            Ok(_) => panic!("non-MCP child unexpectedly completed the handshake"),
            Err(error) => error,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn disabled_stderr_capture_still_drains_more_than_the_pipe_capacity() {
        let mut options = CoreDiagnosticsOptions::default().stdio_stderr;
        options.enabled = false;
        let error = connect_failure_with_stderr(
            "i=0; while [ \"$i\" -lt 4096 ]; do printf 'STDERR_SENTINEL-%s-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n' \"$i\" >&2; i=$((i+1)); done; exit 1",
            options,
        )
        .await;
        assert!(!error.message().contains("STDERR_SENTINEL"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stderr_tail_and_error_inclusion_are_independently_configurable() {
        let script = "printf 'STDERR_SENTINEL first\\nSTDERR_SENTINEL final\\n' >&2; exit 1";
        let captured =
            connect_failure_with_stderr(script, CoreDiagnosticsOptions::default().stdio_stderr)
                .await;
        assert!(captured.message().contains("STDERR_SENTINEL final"));

        let mut no_tail = CoreDiagnosticsOptions::default().stdio_stderr;
        no_tail.tail_lines = 0;
        let without_tail = connect_failure_with_stderr(script, no_tail).await;
        assert!(!without_tail.message().contains("STDERR_SENTINEL"));

        let mut no_error_text = CoreDiagnosticsOptions::default().stdio_stderr;
        no_error_text.include_in_error = false;
        let without_error_text = connect_failure_with_stderr(script, no_error_text).await;
        assert!(!without_error_text.message().contains("STDERR_SENTINEL"));
        assert!(without_error_text
            .message()
            .contains("exited during startup"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn natural_wrapper_exit_kills_its_leftover_group() {
        use crate::config::ServerConfig;
        use crate::events::EventBus;
        use crate::registry::ServiceRegistry;
        use crate::transport::handler::McpStoreClientHandler;

        let instance_id = instance();
        // The wrapper exits immediately while a background descendant keeps
        // running: the leftover must die with the launch's process group, not
        // linger for its full sleep as an orphan.
        let config = ServerConfig {
            command: Some("/bin/sh".to_string()),
            args: vec!["-c".to_string(), "sleep 41 & exit 9".to_string()],
            ..ServerConfig::default()
        };
        let handler =
            McpStoreClientHandler::new(instance_id, ServiceRegistry::new(), EventBus::new());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::connect(
                "stdio-group-test",
                &config,
                handler,
                instance_id,
                1,
                None,
                None,
                true,
                CoreDiagnosticsOptions::default().stdio_stderr,
            ),
        )
        .await
        .expect("the wrapper's early exit must fail the connect fast");
        assert!(result.is_err(), "the wrapper exited; the handshake must fail");

        let leftover_alive = || async {
            tokio::process::Command::new("pgrep")
                .args(["-f", "sleep 41"])
                .output()
                .await
                .ok()
                .map(|out| !out.stdout.is_empty())
                .unwrap_or(false)
        };
        for _ in 0..40 {
            if !leftover_alive().await {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the wrapper's leftover `sleep 41` outlived its launch");
    }

    /// A config that is BOTH lifecycle-invalid and unspawnable must fail as
    /// ConfigInvalid with no process ever attempted — lifecycle validation
    /// runs before the spawn. The same unspawnable command with a valid
    /// lifecycle reports the spawn failure instead.
    #[cfg(unix)]
    #[tokio::test]
    async fn lifecycle_validation_outranks_spawn_and_never_spawns() {
        use crate::config::ServerConfig;
        use crate::events::EventBus;
        use crate::registry::ServiceRegistry;
        use crate::transport::handler::McpStoreClientHandler;

        let pin = serde_json::from_str::<crate::config::ProtocolVersionPin>("\"2026-07-28\"")
            .expect("a known version must deserialize");
        let lifecycle_invalid = ServerConfig {
            command: Some("definitely-not-a-real-binary-xyz".to_string()),
            mcpstore: Some(crate::config::McpStoreExtension {
                scopes: crate::config::ScopeDeclarations::store_only(),
                lifecycle: None,
                handshake_mode: Some(crate::config::HandshakeMode::Initialize),
                protocol_version: Some(pin),
                revision: 1,
                extra: Default::default(),
            }),
            ..ServerConfig::default()
        };
        let config_error = {
            let instance_id = instance();
            let handler = McpStoreClientHandler::new(
                instance_id,
                ServiceRegistry::new(),
                EventBus::new(),
            );
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                super::connect(
                    "stdio-validation-test",
                    &lifecycle_invalid,
                    handler,
                    instance_id,
                    1,
                    None,
                    None,
                    true,
                    CoreDiagnosticsOptions::default().stdio_stderr,
                ),
            )
            .await
            .expect("config validation must fail fast, not hang");
            match result {
                Ok(_) => panic!("a lifecycle-invalid config must not connect"),
                Err(error) => error,
            }
        };
        assert_eq!(
            config_error.code(),
            crate::error::FailureCode::ConfigInvalid,
            "lifecycle validation outranks the spawn: {config_error}"
        );

        let spawn_only = ServerConfig {
            command: Some("definitely-not-a-real-binary-xyz".to_string()),
            ..ServerConfig::default()
        };
        let instance_id = instance();
        let handler =
            McpStoreClientHandler::new(instance_id, ServiceRegistry::new(), EventBus::new());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::connect(
                "stdio-validation-test",
                &spawn_only,
                handler,
                instance_id,
                1,
                None,
                None,
                true,
                CoreDiagnosticsOptions::default().stdio_stderr,
            ),
        )
        .await
        .expect("spawn failure must surface fast");
        let spawn_error = match result {
            Ok(_) => panic!("a nonexistent binary must not connect"),
            Err(error) => error,
        };
        assert_eq!(
            spawn_error.code(),
            crate::error::FailureCode::ConnectionSpawnFailed,
            "a valid lifecycle with an unspawnable command reports the spawn: {spawn_error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stderr_runtime_log_forwarding_is_independently_configurable() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone, Default)]
        struct LogBuffer(Arc<Mutex<Vec<u8>>>);
        struct LogGuard(Arc<Mutex<Vec<u8>>>);

        impl<'a> MakeWriter<'a> for LogBuffer {
            type Writer = LogGuard;

            fn make_writer(&'a self) -> Self::Writer {
                LogGuard(Arc::clone(&self.0))
            }
        }

        impl Write for LogGuard {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let logs = LogBuffer::default();
        let subscriber = || {
            tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(logs.clone())
                .finish()
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let script = "printf 'FORWARD_SENTINEL\\n' >&2; exit 1";

        let mut disabled = CoreDiagnosticsOptions::default().stdio_stderr;
        disabled.forward_to_runtime_log = false;
        tracing::subscriber::with_default(subscriber(), || {
            runtime.block_on(connect_failure_with_stderr(script, disabled));
        });
        let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(!output.contains("FORWARD_SENTINEL"), "got: {output}");

        tracing::subscriber::with_default(subscriber(), || {
            runtime.block_on(connect_failure_with_stderr(
                script,
                CoreDiagnosticsOptions::default().stdio_stderr,
            ));
        });
        let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("FORWARD_SENTINEL"));
    }

    fn instance() -> InstanceId {
        ServiceInstanceKey::new("stdio-timing-test", ScopeRef::Store).instance_id()
    }

    #[test]
    fn stdout_observer_correlates_split_and_coalesced_jsonrpc_lines() {
        let instance_id = instance();
        let split = CallTrace::register("stdio-split");
        let coalesced = CallTrace::register("stdio-coalesced");
        bind_jsonrpc_trace(&instance_id.to_string(), "41".to_string(), split.clone());
        bind_jsonrpc_trace(
            &instance_id.to_string(),
            "42".to_string(),
            coalesced.clone(),
        );
        let mut stdout = ObservedStdout::new(tokio::io::empty(), instance_id);

        stdout.observe_bytes(
            br#"{"jsonrpc":"2.0","id":41,"method":"elicitation/create","params":{}}
"#,
            Instant::now(),
        );
        assert!(split.timing().first_byte_ms.is_none());
        assert!(split.timing().response_read_ms.is_none());

        let split_start = Instant::now();
        stdout.observe_bytes(br#"{"jsonrpc":"2.0","id":41,"#, split_start);
        stdout.observe_bytes(
            concat!(
                "\"result\":{}}\n",
                "{\"jsonrpc\":\"2.0\",\"id\":42,\"result\":{}}\n"
            )
            .as_bytes(),
            Instant::now(),
        );

        assert!(split.timing().first_byte_ms.is_some());
        assert!(split.timing().response_read_ms.is_some());
        assert!(coalesced.timing().first_byte_ms.is_some());
        assert!(coalesced.timing().response_read_ms.is_some());
        split.unregister();
        coalesced.unregister();
    }

    fn lines(raw: &str) -> Vec<String> {
        raw.lines().map(String::from).collect()
    }

    #[test]
    fn cause_extracts_node_js_error_code_line() {
        let raw = "\
node:internal/modules/esm/resolve:262
    throw new ERR_UNSUPPORTED_DIR_IMPORT(path, basePath, String(resolved));
          ^
Error [ERR_UNSUPPORTED_DIR_IMPORT]: Directory import '.../zod/v3' is not supported resolving ES modules imported from .../zod-compat.js
    at finalizeResolution (node:internal/modules/esm/resolve:262:11)
    at moduleResolve (node:internal/modules/esm/resolve:864:10) {
  code: 'ERR_UNSUPPORTED_DIR_IMPORT',
}
Node.js v24.13.0
";
        let cause = extract_startup_cause(&lines(raw)).expect("a cause");
        assert!(
            cause.contains("ERR_UNSUPPORTED_DIR_IMPORT") && cause.contains("Directory import"),
            "got: {cause}"
        );
    }

    #[test]
    fn cause_extracts_python_import_error() {
        let raw = "\
Installed 31 packages in 29ms
Traceback (most recent call last):
  File \"mcp-server-time\", line 6, in <module>
    from mcp_server_time import main
  File \"server.py\", line 12, in <module>
    from mcp.shared.exceptions import McpError
ImportError: cannot import name 'McpError' from 'mcp.shared.exceptions'. Did you mean: 'MCPError'?
";
        let cause = extract_startup_cause(&lines(raw)).expect("a cause");
        assert!(
            cause.starts_with("ImportError:") && cause.contains("McpError"),
            "got: {cause}"
        );
    }

    #[test]
    fn cause_falls_back_to_last_meaningful_line_without_an_error_headline() {
        let raw = "\
some server banner line
another descriptive line
";
        let cause = extract_startup_cause(&lines(raw)).expect("a cause");
        assert_eq!(cause, "another descriptive line");
    }

    #[test]
    fn cause_returns_none_for_pure_noise() {
        let raw = "\
Installed 3 packages
Node.js v24.13.0
    at someFrame (file:1:1)
";
        assert!(extract_startup_cause(&lines(raw)).is_none());
    }
}
