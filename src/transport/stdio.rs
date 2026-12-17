use std::collections::VecDeque;
use std::fmt::Display;
use std::io;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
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

/// Test-only: forces the monitor-thread spawn to fail so the handover-fault
/// path (guard-run disposal, failed receipt) can be exercised end to end.
/// Scoped to one store namespace + instance: a concurrent test's connect is
/// never hit, and dropping the guard revokes the fault.
#[cfg(test)]
static MONITOR_FAULTS: std::sync::Mutex<Vec<(
    String,
    crate::identity::InstanceId,
    Option<std::path::PathBuf>,
)>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) struct MonitorFaultGuard(
    String,
    crate::identity::InstanceId,
    Option<std::path::PathBuf>,
);

#[cfg(test)]
impl Drop for MonitorFaultGuard {
    fn drop(&mut self) {
        MONITOR_FAULTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|(namespace, instance_id, _)| {
                namespace != &self.0 || instance_id != &self.1
            });
    }
}

/// Arm the monitor-handover fault for one (namespace, instance); hold the
/// guard for as long as the fault should stay armed. `wait_file` makes the
/// trigger block until that fixture file exists (bounded): a group-disposal
/// fault that fires before the background group is forked proves nothing —
/// the identity file is the fixture's signal that the tree is complete.
#[cfg(test)]
pub(crate) fn arm_monitor_fault(
    namespace: &str,
    instance_id: crate::identity::InstanceId,
    wait_file: Option<std::path::PathBuf>,
) -> MonitorFaultGuard {
    MONITOR_FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((namespace.to_string(), instance_id, wait_file.clone()));
    MonitorFaultGuard(namespace.to_string(), instance_id, wait_file)
}

#[cfg(test)]
fn monitor_fault_armed(namespace: &str, instance_id: &crate::identity::InstanceId) -> bool {
    let wait_file = MONITOR_FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .find(|(armed_ns, armed_id, _)| armed_ns == namespace && armed_id == instance_id)
        .and_then(|(_, _, file)| file.clone());
    if let Some(file) = wait_file {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !file.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    MONITOR_FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .any(|(armed_ns, armed_id, _)| armed_ns == namespace && armed_id == instance_id)
}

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

/// Why a running child must die. The monitor suppresses the process-exit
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

impl Termination {
    fn slot_value(self) -> u8 {
        match self {
            Termination::Shutdown => 2,
            Termination::Cancel => 1,
        }
    }
}

/// Termination request slot shared by every owner of one launch. A plain
/// atomic instead of a channel because the consumer is a plain OS thread
/// that must act on the request even when the runtime that spawned the
/// connection is already gone.
type TerminationSlot = AtomicU8;

fn request_termination(slot: &TerminationSlot, reason: Termination) {
    slot.store(reason.slot_value(), Ordering::Release);
}

fn termination_requested(slot: &TerminationSlot) -> bool {
    slot.load(Ordering::Acquire) != 0
}

/// How one launch's full disposal ended. The lifecycle owner — the monitor
/// thread, or the detached reaper a dropped guard spawns — completes
/// exactly one receipt per real spawn; nobody else touches it.
#[derive(Debug, Clone, PartialEq)]
pub enum LaunchOutcome {
    /// Tree terminated, reaped, and the child handle released.
    Settled,
    /// Disposal hit an error on the way; the detail is best-effort.
    Failed(String),
}

/// The handle a launch's owner uses to complete its receipt, carrying the
/// receipt's index so the successful handover can claim the launch out of
/// boundary cancellations.
pub(crate) struct LaunchReceiptSender {
    index: usize,
    sender: tokio::sync::oneshot::Sender<LaunchOutcome>,
}

impl LaunchReceiptSender {
    fn send(self, outcome: LaunchOutcome) {
        let _ = self.sender.send(outcome);
    }

    /// Test twin of `send` that reports whether the receiver was still
    /// listening — the assertion behind "settlement spared the claimed
    /// winner's receiver".
    #[cfg(test)]
    fn send_reporting_delivery(self, outcome: LaunchOutcome) -> bool {
        self.sender.send(outcome).is_ok()
    }
}

/// One registered launch: its termination slot (so a boundary cancellation
/// can reach a launch whose `StdioProcess` was never constructed), its
/// receipt receiver, and whether a live connection has taken the launch
/// over — a claimed launch dies only through its own owner's shutdown, and
/// a boundary cancellation must leave it running.
#[derive(Debug)]
struct LaunchReceipt {
    terminate: std::sync::Arc<TerminationSlot>,
    receiver: tokio::sync::oneshot::Receiver<LaunchOutcome>,
    claimed: std::sync::atomic::AtomicBool,
}

/// Per-connect receipts for every real spawn, filled by `stdio::connect`
/// before its first cancellable handshake wait. A connect span dropped by
/// a timeout can no longer await anything — but the return boundary still
/// reaches the receipts from here and waits out the disposal each launch
/// owes, so a host that returns immediately never orphans a tree.
#[derive(Debug, Default)]
pub struct LaunchReceipts {
    launches: std::sync::Mutex<Vec<LaunchReceipt>>,
}

impl LaunchReceipts {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Register a launch under `terminate` as its cancellation point.
    /// Returns the receipt sender; the launch's owner completes it exactly
    /// once.
    fn register(
        &self,
        terminate: std::sync::Arc<TerminationSlot>,
    ) -> LaunchReceiptSender {
        let mut launches = self
            .launches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index = launches.len();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        launches.push(LaunchReceipt {
            terminate,
            receiver,
            claimed: std::sync::atomic::AtomicBool::new(false),
        });
        LaunchReceiptSender { index, sender }
    }

    /// A live connection took the launch over: its `StdioProcess` owns the
    /// termination slot now, so boundary cancellations must spare it.
    pub(crate) fn claim(&self, index: usize) {
        if let Some(receipt) = self
            .launches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(index)
        {
            receipt.claimed.store(true, Ordering::Release);
        }
    }

    /// Request cancellation of every launch this attempt still owns. A
    /// boundary that is about to tear a half-built attempt down calls this
    /// FIRST — the monitor (or a dropped guard's detached reaper) then
    /// performs the group kill and the reap even if the caller never waits
    /// for the receipt. Claimed launches — live pool connections — are
    /// untouched.
    pub(crate) fn request_cancel_all(&self) {
        for receipt in self
            .launches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
        {
            if !receipt.claimed.load(Ordering::Acquire) {
                request_termination(&receipt.terminate, Termination::Cancel);
            }
        }
    }

    /// Await every launch registered so far, all under one absolute
    /// deadline, and return the per-launch outcomes in spawn order. The
    /// deadline fails every receipt that has NOT arrived by then — and only
    /// those: a receipt that has arrived reports its true outcome even when
    /// settlement reads it after the deadline (tokio accepts an already-ready
    /// result at zero remaining time), so a completed disposal is never
    /// rewritten into a failure by a caller that arrives late. A sender
    /// dropped without sending (its owner died before settling) reports as
    /// `Failed` — a missing receipt is a disposal that must not be assumed.
    pub(crate) async fn settle_all(
        &self,
        deadline: std::time::Instant,
    ) -> Vec<(usize, LaunchOutcome)> {
        let receivers: Vec<(usize, tokio::sync::oneshot::Receiver<LaunchOutcome>)> = self
            .launches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .enumerate()
            .map(|(index, receipt)| (index, receipt.receiver))
            .collect();
        self.await_receipts(receivers, deadline).await
    }

    /// The success-path twin of `settle_all`: consume what the attempt
    /// still owns — a handshake fallback's failed predecessors chief among
    /// them — while leaving claimed launches to their long-term owner (the
    /// live connection), whose disposal receipt belongs to the connection's
    /// own lifecycle, not to the connect that built it. Returned outcomes
    /// carry the spawn index so a caller can name the anomaly.
    pub(crate) async fn settle_unclaimed(
        &self,
        deadline: std::time::Instant,
    ) -> Vec<(usize, LaunchOutcome)> {
        // The guard lives only inside this block: an async fn generator
        // captures a drop type through an explicit `drop()` call, and a
        // guard held across the await below would make this future !Send.
        let receivers = {
            let mut launches = self
                .launches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut receivers = Vec::new();
            let mut survivors = Vec::new();
            for (index, receipt) in launches.drain(..).enumerate() {
                if receipt.claimed.load(Ordering::Acquire) {
                    survivors.push(receipt);
                } else {
                    receivers.push((index, receipt.receiver));
                }
            }
            *launches = survivors;
            receivers
        };
        self.await_receipts(receivers, deadline).await
    }

    async fn await_receipts(
        &self,
        receivers: Vec<(usize, tokio::sync::oneshot::Receiver<LaunchOutcome>)>,
        deadline: std::time::Instant,
    ) -> Vec<(usize, LaunchOutcome)> {
        let mut outcomes = Vec::with_capacity(receivers.len());
        for (index, receiver) in receivers {
            let launch = index + 1;
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let outcome = match tokio::time::timeout(remaining, receiver).await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(_)) => {
                    LaunchOutcome::Failed("launch owner dropped the receipt".into())
                }
                Err(_) => {
                    LaunchOutcome::Failed("disposal did not settle before the deadline".into())
                }
            };
            tracing::debug!(launch, ?outcome, "[STDIO] launch disposal settled");
            outcomes.push((launch, outcome));
        }
        outcomes
    }
}

pub(super) struct StdioProcess {
    /// PID captured at spawn. None only if the OS already reaped it before
    /// we read the id.
    pid: Option<u32>,
    exited: Arc<AtomicBool>,
    /// Termination request to the monitor thread — the only entity that
    /// ever signals the process.
    terminate: Arc<TerminationSlot>,
}

impl StdioProcess {
    /// PID of the spawned service process (resource sampling, diagnostics).
    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub(super) fn is_running(&self) -> bool {
        !self.exited.load(Ordering::Acquire)
    }

    pub(super) async fn shutdown(self) {
        request_termination(&self.terminate, Termination::Shutdown);
        // A disconnect must answer only after the process is really gone:
        // the monitor kills and reaps on request, wait for it (bounded — a
        // wedged child cannot hang the caller).
        await_exit(&self.exited, std::time::Duration::from_secs(2)).await;
    }
}

impl Drop for StdioProcess {
    fn drop(&mut self) {
        // A StdioProcess discarded without shutdown (its owning connection
        // dropped wholesale) still owes the tree a termination, and the
        // monitor thread acts on the request regardless of any runtime.
        self.terminate
            .compare_exchange(
                0,
                Termination::Cancel.slot_value(),
                Ordering::Release,
                Ordering::Relaxed,
            )
            .ok();
    }
}

/// Kill what is left of the child's process group. The group id equals the
/// leader's pid. Called while the leader is still unreaped — its zombie
/// keeps the pid, and therefore the group id, reserved for this launch — so
/// the signal cannot land in a group the number was recycled into. The probe
/// additionally spares an already-empty group the kill. A signal that
/// actually failed is an error, not a success: descendants may survive and
/// the caller must not report the disposal as settled.
#[cfg(unix)]
fn kill_leftover_process_group(pid: u32) -> Result<(), String> {
    let pgid = pid as libc::pid_t;
    let probe = unsafe { libc::kill(-pgid, 0) };
    if probe == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
        let killed = unsafe { libc::kill(-pgid, libc::SIGKILL) };
        if killed != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                // The group emptied between the probe and the kill: nothing
                // left to terminate.
                return Ok(());
            }
            return Err(format!("process group -{pgid} survived SIGKILL: {error}"));
        }
    }
    Ok(())
}

/// Terminate the whole process tree of a child whose leader is still
/// unreaped. The child led its own process group, so `-pid` reaches every
/// descendant the launch created; the direct pid is signaled too in case the
/// group kill failed or the child already left its group. Only the monitor
/// thread — which holds the unreaped child and is therefore the pid's
/// authoritative owner — calls this. A `Group gone` answer means both
/// signals found nothing (the tree already exited); any other double
/// failure means something of the tree may survive and is an error.
#[cfg(unix)]
fn kill_process_tree(pid: u32) -> Result<(), String> {
    let pid = pid as libc::pid_t;
    let group = unsafe { libc::kill(-pid, libc::SIGKILL) };
    let direct = unsafe { libc::kill(pid, libc::SIGKILL) };
    if group != 0 && direct != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(format!("process tree -{pid} survived SIGKILL: {error}"));
    }
    Ok(())
}

/// Exit check that never reaps: `ExitPending` means the child exited but is
/// deliberately left a zombie so its pid — and with it the process-group id —
/// stays reserved until the group termination has landed.
#[cfg(unix)]
enum ExitCheck {
    ExitPending,
    StillRunning,
    Gone,
}

#[cfg(unix)]
fn exit_pending_without_reaping(pid: u32) -> ExitCheck {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    };
    if result == 0 {
        if unsafe { info.si_pid() } == pid as i32 {
            ExitCheck::ExitPending
        } else {
            ExitCheck::StillRunning
        }
    } else {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ECHILD) => ExitCheck::Gone,
            _ => ExitCheck::StillRunning,
        }
    }
}

/// Reap through the child handle until the exit status is out. tokio's
/// `try_wait` is the authoritative reap AND disarms kill-on-drop, so once it
/// returns `Some` the handle can simply drop — releasing its allocations and
/// file handles — without signaling anything. A reap that keeps erroring is
/// reported as a failed disposal instead of being papered over.
fn reap_through_handle(child: &mut tokio::process::Child) -> LaunchOutcome {
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return LaunchOutcome::Settled,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(error) => return LaunchOutcome::Failed(format!("reap failed: {error}")),
        }
    }
}

/// How long a launch disposed without its monitor may take to reap after the
/// group kill. A SIGKILLed tree reaps in milliseconds; the cap only bounds a
/// wedged kernel or handle.
const ORPHAN_REAP_CAP: std::time::Duration = std::time::Duration::from_secs(2);

/// Dispose a launch whose monitor thread never took ownership: kill the
/// whole group while the leader is unreaped, reap through the handle under
/// a cap, complete the receipt, and confirm the exit flag. Blocking — only
/// called from the detached reaper thread or a failure path just before the
/// error surfaces. Every real spawn without a monitor ends exactly here, so
/// a handover failure cannot leave descendants behind on direct-kill-only
/// semantics. A disposal only reads `Settled` when every termination
/// landed: a failed group signal or a failed start_kill keeps descendants
/// alive past the direct child's reap, so the receipt reports the failure
/// even when the leader itself reaped fine.
fn dispose_launch_without_monitor(
    pid: Option<u32>,
    mut child: tokio::process::Child,
    receipt: LaunchReceiptSender,
    exited: &AtomicBool,
) -> LaunchOutcome {
    let mut failures: Vec<String> = Vec::new();
    if let Err(error) = child.start_kill() {
        failures.push(format!("start_kill failed: {error}"));
    }
    #[cfg(unix)]
    if let Some(pid) = pid {
        if let Err(detail) = kill_leftover_process_group(pid) {
            failures.push(detail);
        }
    }
    let deadline = std::time::Instant::now() + ORPHAN_REAP_CAP;
    let reaped = loop {
        match child.try_wait() {
            Ok(Some(_)) => break LaunchOutcome::Settled,
            Ok(None) if std::time::Instant::now() >= deadline => {
                break LaunchOutcome::Failed(
                    "monitor handover failed and the orphaned child did not reap in time"
                        .into(),
                );
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(error) => {
                break LaunchOutcome::Failed(format!("reap failed: {error}"))
            }
        }
    };
    drop(child);
    let outcome = compose_dispose_outcome(failures, reaped);
    receipt.send(outcome.clone());
    exited.store(true, Ordering::Release);
    outcome
}

/// The receipt tells the truth about the whole tree, not just the leader:
/// termination failures stack with the reap outcome, and any failure turns
/// the disposal `Failed` — a `Settled` receipt must mean "nothing of this
/// launch survived", which a reaped leader alone does not prove.
fn compose_dispose_outcome(failures: Vec<String>, reap: LaunchOutcome) -> LaunchOutcome {
    match (failures.is_empty(), reap) {
        (true, settled) => settled,
        (false, reap) => LaunchOutcome::Failed(format!(
            "{}; leader-reap outcome {reap:?}",
            failures.join("; ")
        )),
    }
}

/// Bounded wait for the monitor thread to confirm the child exited.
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

/// Report one natural process exit to the health machinery. A requested exit
/// belongs to the cancel/shutdown that caused it and is never reported; the
/// observation carries the connection generation so a report from a replaced
/// or fallback process is dropped instead of tearing down the live one.
fn report_natural_exit(
    supervisor: Option<Arc<InstanceSupervisor>>,
    runtime: Option<tokio::runtime::Handle>,
    instance_id: InstanceId,
    connection_epoch: u64,
) {
    if let (Some(supervisor), Some(runtime)) = (supervisor, runtime) {
        let observed_at = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        let observation = crate::health::state_machine::HealthObservation {
            observed_at,
            kind: crate::health::state_machine::ObservationKind::ProcessExit,
            succeeded: false,
            latency_ms: None,
            connection_epoch: Some(connection_epoch),
        };
        // The health machinery lives on the spawning runtime; if that runtime
        // is already gone there is nothing left to observe into, and the
        // spawn fails harmlessly.
        let _ = runtime.spawn(async move {
            let _ = supervisor.observe_and_commit(instance_id, observation).await;
        });
    }
}

/// The single owner of one spawned launch, running as a plain OS thread:
/// waits for a natural exit or a termination request, terminates the process
/// group while the leader's identity is still held (the leader is left a
/// zombie — unreaped — until every signal has landed), then reaps through
/// the handle, completes the launch's receipt, and only then reports the
/// exit. Everything here survives the runtime being destroyed
/// mid-handshake: the tree dies, is reaped, and its receipt lands no matter
/// what.
#[cfg(unix)]
fn run_stdio_monitor(
    child_pid: Option<u32>,
    mut child: tokio::process::Child,
    terminate: Arc<TerminationSlot>,
    exited: Arc<AtomicBool>,
    receipt: LaunchReceiptSender,
    instance_id: InstanceId,
    connection_epoch: u64,
    supervisor: Option<Arc<InstanceSupervisor>>,
    runtime: Option<tokio::runtime::Handle>,
) {
    let mut requested = termination_requested(&terminate);
    // A missing pid means the OS (or tokio) already reaped the launch
    // before its pid could be read: nothing left to own or signal, and the
    // reap below observes the same fact through the handle.
    let mut exit_pending = child_pid.is_none();
    while !requested && !exit_pending {
        let pid = child_pid.expect("pid checked by exit_pending above");
        match exit_pending_without_reaping(pid) {
            ExitCheck::ExitPending => exit_pending = true,
            ExitCheck::Gone => break,
            ExitCheck::StillRunning => {
                if termination_requested(&terminate) {
                    requested = true;
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
    }
    let mut failures: Vec<String> = Vec::new();
    if let Some(pid) = child_pid {
        // Group termination lands BEFORE the reap: the unreaped leader keeps
        // its pid — and therefore the group id — reserved for this launch, so
        // the signal cannot reach a group the number was recycled into. The
        // old reap-then-probe-then-kill order left exactly that window. A
        // signal that failed is recorded: the receipt must not read `Settled`
        // while a descendant may have survived it.
        if requested {
            if let Err(detail) = kill_process_tree(pid) {
                failures.push(detail);
            }
        } else if exit_pending {
            if let Err(detail) = kill_leftover_process_group(pid) {
                failures.push(detail);
            }
        }
    }
    let reaped = reap_through_handle(&mut child);
    // The reap disarmed kill-on-drop: this drop is the handle release, not a
    // signal. (The old libc reap + mem::forget leak kept the handle's
    // allocations and file handles alive forever.)
    drop(child);
    let outcome = compose_dispose_outcome(failures, reaped);
    receipt.send(outcome);
    exited.store(true, Ordering::Release);
    if !requested && exit_pending && child_pid.is_some() {
        report_natural_exit(supervisor, runtime, instance_id, connection_epoch);
    }
}

/// Non-unix twin: no process groups (the child does not lead one), so the
/// identity-held termination reduces to kill-then-poll-reap on the single
/// owned handle.
#[cfg(not(unix))]
fn run_stdio_monitor(
    child_pid: Option<u32>,
    mut child: tokio::process::Child,
    terminate: Arc<TerminationSlot>,
    exited: Arc<AtomicBool>,
    receipt: LaunchReceiptSender,
    instance_id: InstanceId,
    connection_epoch: u64,
    supervisor: Option<Arc<InstanceSupervisor>>,
    runtime: Option<tokio::runtime::Handle>,
) {
    let mut requested = termination_requested(&terminate);
    let already_gone = child_pid.is_none();
    if !already_gone && !requested {
        while !requested {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if termination_requested(&terminate) {
                        requested = true;
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
                Err(_) => break,
            }
        }
    }
    if !already_gone && requested {
        child.start_kill().ok();
    }
    let outcome = if already_gone {
        LaunchOutcome::Settled
    } else {
        reap_through_handle(&mut child)
    };
    drop(child);
    receipt.send(outcome);
    exited.store(true, Ordering::Release);
    if !requested && !already_gone {
        report_natural_exit(supervisor, runtime, instance_id, connection_epoch);
    }
}

/// Armed across the connect span. The child has exactly one owner at every
/// moment: the guard itself before the monitor thread exists (pipe
/// extraction can still fail with `?`), then the monitor thread. Signaling
/// has one owner too: the guard never signals by numeric pid — termination
/// requests go through the shared slot, and the monitor only acts while the
/// child is unreaped, so no path can signal a pid it already reaped.
struct SpawnGuard {
    exited: Arc<AtomicBool>,
    terminate: Arc<TerminationSlot>,
    /// PID captured at spawn — the detached reaper group-kills through it
    /// while the leader is still unreaped.
    pid: Option<u32>,
    /// `Some` until the monitor thread takes the child.
    child: Option<tokio::process::Child>,
    armed: bool,
    /// The launch's receipt, held until the monitor thread takes over as
    /// the owner — a guard that has to dispose the child itself (pipe-prep
    /// failure) completes the receipt from its detached reaper instead.
    receipt: Option<LaunchReceiptSender>,
}

impl SpawnGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Full termination for a failed connect or a shutdown: store the reason
    /// in the slot — the monitor is the single owner that signals and reaps
    /// — then bounded-await its exit confirmation. Consumes the guard so its
    /// `Drop` stays silent.
    async fn terminate(self, reason: Termination, exited: &AtomicBool) {
        let mut guard = self;
        guard.armed = false;
        request_termination(&guard.terminate, reason);
        await_exit(exited, std::time::Duration::from_secs(2)).await;
    }
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(child) = self.child.take() {
            // The monitor thread does not exist yet: the guard still owns
            // the child (a pipe-extraction failure, or a monitor spawn that
            // failed before the handover). Kill the whole group and reap it
            // on a detached OS thread — the reap disarms kill-on-drop, the
            // handle's resources go with its drop, and the receipt tells
            // the boundary the disposal landed. All of it survives a
            // runtime teardown. The child and the receipt are handed over
            // through a channel so a thread the OS refused to create
            // cannot swallow them inside the dropped closure: this side
            // stays the owner and runs the bounded disposal inline.
            let receipt = self
                .receipt
                .take()
                .expect("a launch still owning its child keeps its receipt");
            let pid = self.pid;
            let exited = Arc::clone(&self.exited);
            type Disposal = (tokio::process::Child, LaunchReceiptSender);
            let (disposal_tx, disposal_rx) = std::sync::mpsc::sync_channel::<Disposal>(1);
            let reaper_pid = pid;
            let reaper_exited = Arc::clone(&exited);
            let reaper = std::thread::Builder::new()
                .name(format!("stdio-dispose-{pid:?}"))
                .spawn(move || {
                    if let Ok((child, receipt)) = disposal_rx.recv() {
                        dispose_launch_without_monitor(reaper_pid, child, receipt, &reaper_exited);
                    }
                });
            match reaper {
                Ok(_) => {
                    let _ = disposal_tx.send((child, receipt));
                }
                Err(spawn_error) => {
                    tracing::error!(
                        "stdio disposal thread could not be created: {spawn_error}; \
                         running the bounded disposal inline"
                    );
                    dispose_launch_without_monitor(pid, child, receipt, &exited);
                }
            }
            return;
        }
        // The monitor thread owns the child: store a cancellation in the
        // slot and return — Drop cannot await, and the monitor (a plain OS
        // thread) completes the kill, the reap, and the receipt with or
        // without a runtime.
        request_termination(&self.terminate, Termination::Cancel);
    }
}

pub(super) async fn connect(
    // Only the test-only monitor fault reads this; production connects
    // never consult it.
    #[cfg_attr(not(test), allow(unused_variables))] store_namespace: &str,
    name: &str,
    config: &ServerConfig,
    handler: McpStoreClientHandler,
    instance_id: InstanceId,
    connection_epoch: u64,
    supervisor: Option<Arc<InstanceSupervisor>>,
    frame_telemetry: Option<Arc<dyn FrameTelemetry>>,
    capture_frame_payload: bool,
    stderr_options: CoreStdioStderrOptions,
    receipts: &LaunchReceipts,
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
    let terminate = Arc::new(TerminationSlot::new(0));
    // The receipt is registered before the first cancellable handshake wait:
    // once this span is dropped by a timeout, the return boundary reaches it
    // through `receipts` and awaits the disposal this launch still owes.
    // The launch's termination slot rides with the receipt, so a boundary
    // cancellation can reach the launch even before the monitor thread
    // exists.
    let receipt = receipts.register(Arc::clone(&terminate));
    let launch_index = receipt.index;
    let mut guard = SpawnGuard {
        exited: Arc::clone(&exited),
        child: Some(child),
        pid: child_pid,
        terminate: Arc::clone(&terminate),
        armed: true,
        receipt: Some(receipt),
    };
    let stdout = guard
        .child
        .as_mut()
        .expect("child stays in the guard until the monitor exists")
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
        .expect("child stays in the guard until the monitor exists")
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
        .expect("child stays in the guard until the monitor exists")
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

    // From here on the monitor thread is the child's single owner AND the
    // only entity that signals it: every termination arrives as a request in
    // the slot, honored only while the child is unreaped, so no path can
    // signal a pid that was already reaped (and possibly reused). A plain OS
    // thread, not a runtime task — the kill and the reap complete even when
    // the runtime that ran this connect is destroyed mid-handshake. The
    // runtime handle is captured HERE (async context) for the natural-exit
    // observation: the monitor thread itself has no runtime context.
    let connect_runtime = tokio::runtime::Handle::try_current().ok();
    #[cfg(test)]
    if monitor_fault_armed(store_namespace, &instance_id) {
        // The guard is still armed and owns BOTH the child and the receipt:
        // dropping it here runs the detached reaper, which kills the whole
        // group, reaps the leader, and settles the receipt — a failed
        // handover is visible at the boundary and never leaves descendants
        // behind on direct-kill-only semantics.
        drop(guard);
        return Err(Error::new(
            FailureCode::ConnectionSpawnFailed,
            format!("failed to spawn the stdio monitor thread for {name} (test fault)"),
        ));
    }
    // The child and its receipt are handed over through a channel, not
    // captured by the closure: a thread spawn that fails would drop the
    // closure together with everything it captured, leaving the child to
    // kill-on-drop — a direct-child kill that cannot reach the group — and
    // the receipt unsent. Handing both over only after the thread exists
    // keeps this side the owner on every failure path, so the disposal
    // below is deterministic.
    type Handover = (
        tokio::process::Child,
        LaunchReceiptSender,
    );
    let (child_tx, child_rx) = std::sync::mpsc::sync_channel::<Handover>(1);
    let monitor_child = guard
        .child
        .take()
        .expect("child stays in the guard until the monitor exists");
    let monitor_exited = Arc::clone(&exited);
    let monitor_terminate = Arc::clone(&terminate);
    let monitor_receipt = guard
        .receipt
        .take()
        .expect("the receipt stays with the launch owner");
    let monitor = std::thread::Builder::new()
        .name(format!("stdio-monitor-{child_pid:?}"))
        .spawn(move || {
            let Ok((monitor_child, monitor_receipt)) = child_rx.recv() else {
                return;
            };
            run_stdio_monitor(
                child_pid,
                monitor_child,
                monitor_terminate,
                monitor_exited,
                monitor_receipt,
                instance_id,
                connection_epoch,
                supervisor,
                connect_runtime,
            )
        });
    let handover_error = if let Err(spawn_error) = monitor {
        // No monitor thread can exist, so the launch was never handed over:
        // dispose it here — group kill while unreaped, capped reap, receipt
        // settled as failed.
        let outcome =
            dispose_launch_without_monitor(child_pid, monitor_child, monitor_receipt, &exited);
        Some((format!("failed to spawn the stdio monitor thread: {spawn_error}"), outcome))
    } else {
        match child_tx.send((monitor_child, monitor_receipt)) {
            Ok(()) => None,
            Err(send_error) => {
                // The thread died before taking the handover; SendError
                // hands the pair back, so this side still owns the launch.
                let (monitor_child, monitor_receipt) = send_error.0;
                let outcome = dispose_launch_without_monitor(
                    child_pid,
                    monitor_child,
                    monitor_receipt,
                    &exited,
                );
                Some((
                    format!("stdio monitor thread died before the handover for {name}"),
                    outcome,
                ))
            }
        }
    };
    if let Some((message, outcome)) = handover_error {
        // No monitor thread owns the launch: it was disposed here — group
        // kill while unreaped, capped reap, receipt settled. The boundary
        // sees the handover as a failed receipt, never a hang, and no
        // descendant outlives the attempt.
        return Err(Error::new(
            FailureCode::ConnectionSpawnFailed,
            format!("{message}; launch disposed without a monitor: {outcome:?}"),
        ));
    }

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
            // The live connection owns the launch now: boundary
            // cancellations must spare it (its own owner shuts it down).
            receipts.claim(launch_index);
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
            // Exit fact and response fact are judged separately: a peer
            // that spoke the protocol proves the exchange happened, so an
            // exit observed alongside a handshake failure is this connect's
            // own teardown (or the server quitting after answering) — see
            // `handshake_peer_responded`. Only a transport-shaped error
            // plus an exit reads as a startup crash.
            let peer_responded = crate::transport::handshake_peer_responded(&err);
            let child_exited = exited.load(Ordering::Acquire);
            let error_tail: &[String] = if stderr_options.include_in_error {
                &tail
            } else {
                &[]
            };
            let detail = format_stdio_connect_failure(
                &err,
                error_tail,
                child_exited,
                peer_responded,
            );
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

    // The disarmed guard drops silently; the termination slot moves to the
    // live client's process handle (dropping a live StdioProcess reads as a
    // cancellation via its Drop, so the tree still dies without a runtime).
    drop(guard);
    Ok((
        client,
        StdioProcess {
            pid: child_pid,
            exited,
            terminate,
        },
    ))
}

/// Build a user-facing message for a stdio connect failure. Three facts
/// decide the framing: the process exited, and the peer answered with a
/// response-shaped message. An exit WITHOUT any response is a server-side
/// startup failure — surface the likely cause. Once the peer has spoken,
/// the real protocol rejection leads and the exit is reported as a
/// secondary fact: an error reply arrived (a `-32601` from a plain server,
/// a malformed discover answer), so the exchange happened and the exit is
/// this attempt's teardown or the server quitting after answering — never
/// a startup crash.
fn format_stdio_connect_failure(
    handshake_error: &impl Display,
    stderr_tail: &[String],
    child_exited: bool,
    peer_responded: bool,
) -> String {
    if child_exited && !peer_responded {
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

    // Process alive, or the peer demonstrably spoke the protocol — a real
    // handshake/protocol failure, with any observed exit as a secondary
    // note.
    let mut detail = format!("MCP handshake failed: {handshake_error}");
    if child_exited {
        detail.push_str(
            "\n  (the service process exited during the failed attempt, after a \
             protocol response was received — the exit belongs to the failed \
             exchange, not to the startup)",
        );
    }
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
    use super::{extract_startup_cause, LaunchReceipts, LaunchOutcome, ObservedStdout, Termination};
    use crate::identity::InstanceId;
    use crate::store::{CoreDiagnosticsOptions, CoreStdioStderrOptions};
    use crate::telemetry::{bind_jsonrpc_trace, CallTrace};
    use crate::{ScopeRef, ServiceInstanceKey};
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use std::time::Instant;

    /// One shared absolute deadline judges every receipt: delivered receipts
    /// report their own outcome, an undelivered one reports failed at the
    /// deadline, and an owner that died before sending is a failed disposal —
    /// never an assumption of success.
    #[tokio::test]
    async fn launch_receipt_settlement_keeps_per_launch_outcomes_under_one_deadline() {
        let receipts = LaunchReceipts::new();
        // #1 hangs; #2 delivers; #3's owner dies without ever sending.
        let _hangs = receipts.register(Arc::new(AtomicU8::new(0)));
        let settles = receipts.register(Arc::new(AtomicU8::new(0)));
        let dropped = receipts.register(Arc::new(AtomicU8::new(0)));
        settles.send(LaunchOutcome::Settled);
        // The dropped sender is the "launch owner dropped the receipt"
        // outcome, not a silent success.
        drop(dropped);

        let outcomes = receipts
            .settle_all(Instant::now() + Duration::from_millis(150))
            .await;
        assert_eq!(
            outcomes,
            vec![
                (
                    1,
                    LaunchOutcome::Failed("disposal did not settle before the deadline".into())
                ),
                (2, LaunchOutcome::Settled),
                (3, LaunchOutcome::Failed("launch owner dropped the receipt".into())),
            ]
        );
    }

    /// Settlement reads receipts, it does not judge completion times: a
    /// disposal that has already arrived reports its true outcome even when
    /// the deadline has passed (never rewritten into a failure by a caller
    /// that arrives late), while one that never arrived by the deadline
    /// fails — and a drained receipt cannot be judged a second time.
    #[tokio::test]
    async fn an_expired_deadline_reports_failures_and_never_re_judges_a_late_delivery() {
        // A completed disposal read after the deadline stays a completion.
        let receipts = LaunchReceipts::new();
        let sender = receipts.register(Arc::new(AtomicU8::new(0)));
        sender.send(LaunchOutcome::Settled);
        let outcomes = receipts
            .settle_all(Instant::now() - Duration::from_millis(1))
            .await;
        assert_eq!(outcomes, vec![(1, LaunchOutcome::Settled)]);

        // A disposal that never arrived fails at the deadline; sending
        // afterwards lands nowhere (the settlement consumed the receiver),
        // and the drained set cannot be re-judged into anything.
        let receipts = LaunchReceipts::new();
        let sender = receipts.register(Arc::new(AtomicU8::new(0)));
        let outcomes = receipts
            .settle_all(Instant::now() - Duration::from_millis(1))
            .await;
        assert_eq!(
            outcomes,
            vec![(
                1,
                LaunchOutcome::Failed("disposal did not settle before the deadline".into())
            )]
        );
        sender.send(LaunchOutcome::Settled);
        assert!(
            receipts
                .settle_all(Instant::now() + Duration::from_secs(1))
                .await
                .is_empty()
        );
    }

    /// A live connection claims its launch: the boundary cancellation that
    /// tears a half-built attempt down must spare it (its own owner shuts it
    /// down), while every unclaimed launch is cancelled through its slot.
    #[tokio::test]
    async fn a_claimed_launch_is_spared_by_the_boundary_cancellation() {
        let receipts = LaunchReceipts::new();
        let live_slot = Arc::new(AtomicU8::new(0));
        let orphan_slot = Arc::new(AtomicU8::new(0));
        let live = receipts.register(Arc::clone(&live_slot));
        let _orphan = receipts.register(Arc::clone(&orphan_slot));

        receipts.claim(live.index);
        receipts.request_cancel_all();
        assert_eq!(
            live_slot.load(Ordering::Acquire),
            0,
            "the claimed launch's termination slot must stay untouched"
        );
        assert_eq!(
            orphan_slot.load(Ordering::Acquire),
            Termination::Cancel.slot_value(),
            "the unclaimed launch is cancelled at the boundary"
        );
    }


    /// A JSON-RPC error reply to the handshake is a protocol response, not
    /// a startup crash: the peer demonstrably speaks the protocol, so the
    /// real rejection leads. The old classification folded every observed
    /// exit into "the service process exited during startup", hiding a
    /// plain `-32601` from a non-MCP server behind a crash story.
    #[cfg(unix)]
    #[tokio::test]
    async fn jsonrpc_rejection_reports_the_protocol_error_not_a_startup_crash() {
        use crate::config::ServerConfig;
        use crate::events::EventBus;
        use crate::registry::ServiceRegistry;
        use crate::transport::handler::McpStoreClientHandler;

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("satellite/cli/tests/fixtures/jsonrpc_reject_server.py");
        let instance_id = instance();
        let config = ServerConfig {
            command: Some("python3".to_string()),
            args: vec![fixture.display().to_string()],
            ..ServerConfig::default()
        };
        let handler =
            McpStoreClientHandler::new(instance_id, ServiceRegistry::new(), EventBus::new());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::connect(
                "stdio-reject-test",
                "transport-tests",
                &config,
                handler,
                instance_id,
                1,
                None,
                None,
                true,
                CoreDiagnosticsOptions::default().stdio_stderr,
                &LaunchReceipts::new(),
            ),
        )
        .await
        .expect("the rejecting server must fail the handshake promptly");
        let error = match result {
            Ok(_) => panic!("a -32601 reject cannot complete the handshake"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(
            message.contains("-32601") || message.contains("method not found"),
            "the real rejection must lead the failure detail: {message}"
        );
        assert!(
            !message.contains("exited during startup"),
            "a peer that answered with an error reply is not a startup crash: {message}"
        );
        assert!(
            message.contains("MCP handshake failed"),
            "a protocol rejection keeps the handshake framing: {message}"
        );
    }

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
                "transport-tests",
                &config,
                handler,
                instance_id,
                1,
                None,
                None,
                true,
                stderr_options,
                &LaunchReceipts::new(),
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
                "transport-tests",
                &config,
                handler,
                instance_id,
                1,
                None,
                None,
                true,
                CoreDiagnosticsOptions::default().stdio_stderr,
                &LaunchReceipts::new(),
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
                    "transport-tests",
                    &lifecycle_invalid,
                    handler,
                    instance_id,
                    1,
                    None,
                    None,
                    true,
                    CoreDiagnosticsOptions::default().stdio_stderr,
                    &LaunchReceipts::new(),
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
                "transport-tests",
                &spawn_only,
                handler,
                instance_id,
                1,
                None,
                None,
                true,
                CoreDiagnosticsOptions::default().stdio_stderr,
                &LaunchReceipts::new(),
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

    /// The receipt tells the truth about the whole tree: a clean kill and
    /// reap reads Settled; any termination failure turns it Failed even
    /// when the leader itself reaped fine.
    #[test]
    fn disposal_outcome_composition_refuses_to_settle_broken_terminations() {
        use super::compose_dispose_outcome;
        assert_eq!(
            compose_dispose_outcome(Vec::new(), LaunchOutcome::Settled),
            LaunchOutcome::Settled
        );
        let reap_failed = LaunchOutcome::Failed("reap failed: boom".into());
        assert_eq!(
            compose_dispose_outcome(Vec::new(), reap_failed.clone()),
            reap_failed
        );
        let composed = compose_dispose_outcome(
            vec!["process group -42 survived SIGKILL: EPERM".into()],
            LaunchOutcome::Settled,
        );
        let LaunchOutcome::Failed(detail) = composed else {
            panic!("a failed group signal must not settle: {composed:?}");
        };
        assert!(detail.contains("survived SIGKILL"), "{detail}");
        let composed = compose_dispose_outcome(
            vec!["group kill failed".into()],
            reap_failed,
        );
        let LaunchOutcome::Failed(detail) = composed else {
            panic!("both failures must compose: {composed:?}");
        };
        assert!(detail.contains("group kill failed") && detail.contains("reap failed"), "{detail}");
    }

    /// The leftover-group kill succeeds against a live group leader it
    /// owns and against an already-empty group.
    #[cfg(unix)]
    #[test]
    fn leftover_group_kill_reports_success_on_live_and_empty_groups() {
        use super::kill_leftover_process_group;
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new("/bin/sleep");
        cmd.arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = cmd.spawn().expect("sleep spawns");
        let pid = child.id();
        kill_leftover_process_group(pid)
            .unwrap_or_else(|e| panic!("a live owned group must kill cleanly: {e}"));
        child.wait().expect("signaled child reaps");
        // The leader is reaped: the group is empty now, and the kill must
        // still read as success rather than a failure.
        kill_leftover_process_group(pid)
            .unwrap_or_else(|e| panic!("an empty group must read as success: {e}"));
    }

    /// The success path consumes what the attempt owns — unclaimed
    /// predecessors settle with their real outcomes — and leaves claimed
    /// launches with their long-term owner: the claimed receiver stays
    /// alive and readable, and a second pass finds nothing unclaimed.
    #[tokio::test]
    async fn success_settlement_reads_predecessors_and_spares_the_claimed_winner() {
        let receipts = LaunchReceipts::new();
        // Launch 2 is the delivered winner; launches 1 and 3 are fallback
        // predecessors. Owner 1 settled cleanly, owner 3 died before
        // sending.
        let claimed = receipts.register(Arc::new(AtomicU8::new(0)));
        let settled_predecessor = receipts.register(Arc::new(AtomicU8::new(0)));
        let dead_owner = receipts.register(Arc::new(AtomicU8::new(0)));
        receipts.claim(claimed.index);
        settled_predecessor.send(LaunchOutcome::Settled);
        drop(dead_owner);
        let deadline = Instant::now() + Duration::from_secs(2);
        let outcomes = receipts.settle_unclaimed(deadline).await;
        assert_eq!(
            outcomes,
            vec![
                (2, LaunchOutcome::Settled),
                (3, LaunchOutcome::Failed("launch owner dropped the receipt".into())),
            ]
        );
        // The claimed winner's receiver survived the pass: its owner can
        // still complete the receipt when the connection itself dies.
        assert!(
            claimed.send_reporting_delivery(LaunchOutcome::Settled),
            "the claimed receiver must stay alive after settlement"
        );
        // And the vec holds only the survivor: a second pass is empty.
        let again = receipts.settle_unclaimed(Instant::now() + Duration::from_secs(1)).await;
        assert!(again.is_empty(), "the claimed winner must not be drained: {again:?}");
    }
}
