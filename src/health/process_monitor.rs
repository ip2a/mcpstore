//! Per-process resource sampling for stdio MCP servers.
//!
//! The daemon spawns stdio services as child processes, so it can read their
//! CPU/RSS directly from the OS. Sampling is query-time: there is no
//! background sampler, nothing is persisted, and the PID is read from the
//! live connection on every query — a restarted server simply reports its new
//! PID and a dead one reports nothing, so there is no stale-PID registry to
//! clean up.
//!
//! CPU% semantics follow a task manager: each refresh computes usage against
//! the previous refresh of the same PID, so values are meaningful when the UI
//! polls a few seconds apart; the first observation of a tree reports `None`.
//!
//! # ponytail: full-table process refresh, one sweep per ~2s
//! Tree discovery goes through parent links of all processes (children lists
//! are unreliable on macOS with partial refreshes). One full sweep is
//! single-digit ms on typical desktops and serves every service queried in
//! the same window; if a busy multi-thousand-process host ever feels it,
//! switch to `ProcessesToUpdate::Some(&[root, ..descendants])`.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use sysinfo::{Pid, ProcessesToUpdate, System};

/// How long one process sweep stays valid for follow-up queries. A panel
/// listing N services is one sweep, not N.
const SWEEP_CACHE_TTL: Duration = Duration::from_secs(2);

/// Resource snapshot of one service's process tree (parent + descendants).
///
/// Wrapper launchers (`npx`/`uvx`/`bunx`) own the real server as a
/// grandchild; without tree aggregation the RSS of such services is
/// under-reported by an order of magnitude, so every number here covers the
/// whole tree rooted at the spawned process.
#[derive(Debug, Clone, Serialize)]
pub struct ProcessResourceSample {
    pub pid: u32,
    /// Tree CPU% over the window since the previous sample of this tree.
    /// `None` on the first observation (no delta window yet).
    pub cpu_percent: Option<f64>,
    /// Tree RSS in bytes.
    pub rss_bytes: u64,
    /// Tree physical footprint in bytes: the pages the process tree actually
    /// charges (dirty + swapped + compressed). Resident RSS double-counts
    /// MADV_FREE pages the allocator already released to the kernel, so
    /// under allocation churn resident climbs without any real pressure —
    /// footprint is the honest number. macOS: `phys_footprint`
    /// (proc_pid_rusage, rusage_info_v1 flavor — what vmmap/Activity
    /// Monitor report). Linux: Pss from /proc/<pid>/smaps_rollup. Windows:
    /// not measured yet; the stub reports a defined zero (not an unread
    /// member) so the missing-reading gate stays macOS/Linux semantics. On
    /// macOS/Linux a read that produces no value never folds a 0 into the
    /// tree totals: the member is recorded in `unread_member_pids`
    /// instead, and the caller decides how to treat the partial sample.
    pub footprint_bytes: u64,
    /// Uptime of the tree root in seconds.
    pub uptime_secs: u64,
    /// Direct children included in the aggregation.
    pub child_pids: Vec<u32>,
    /// Every tree member the walk enumerated: the root, its direct children
    /// and all further descendants. The aggregate byte counts above cover
    /// exactly these processes.
    pub member_pids: Vec<u32>,
    /// Enumerated members whose per-process footprint read produced no
    /// value — a process that raced to exit between the sweep and the read,
    /// or a read the platform refused. Empty means the aggregate above
    /// covered every enumerated member; a non-empty list means the sample
    /// is partial and the tree totals undercount by the unread members.
    pub unread_member_pids: Vec<u32>,
}

#[derive(Debug, Default)]
struct Sweep {
    at: Option<Instant>,
    by_pid: HashMap<u32, ProcessResourceSample>,
}

/// Physical footprint of one process (see `ProcessResourceSample::
/// footprint_bytes` for the semantics and platform table). `None` = the
/// read produced no value (process raced to exit, or the platform refused
/// the read) — callers must not fold that into the tree total.
#[cfg(target_os = "macos")]
fn process_footprint(pid: u32) -> Option<u64> {
    // Full rusage_info_v1 mirror of the macOS SDK layout
    // (sys/resource.h): the kernel writes the whole struct for the
    // requested flavor, so a partial definition would leave the tail of
    // our buffer overwritten past its end. phys_footprint is at offset
    // 72 in every flavor that carries it.
    #[repr(C)]
    struct RusageInfoV1 {
        uuid: [u8; 16],
        user_time: u64,
        system_time: u64,
        pkg_idle_wkups: u64,
        interrupt_wkups: u64,
        pageins: u64,
        wired_size: u64,
        resident_size: u64,
        phys_footprint: u64,
        proc_start_abstime: u64,
        proc_exit_abstime: u64,
        child_user_time: u64,
        child_system_time: u64,
        child_pkg_idle_wkups: u64,
        child_interrupt_wkups: u64,
        child_pageins: u64,
        child_elapsed_abstime: u64,
    }
    const _: () = assert!(std::mem::size_of::<RusageInfoV1>() == 144);
    const RUSAGE_INFO_V1: i32 = 1;
    extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut RusageInfoV1) -> i32;
    }
    let mut info: RusageInfoV1 = unsafe { std::mem::zeroed() };
    if unsafe { proc_pid_rusage(pid as i32, RUSAGE_INFO_V1, &mut info) } == 0 {
        Some(info.phys_footprint)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn process_footprint(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pss:") {
            let kb: u64 = rest
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse()
                .ok()?;
            return Some(kb * 1024);
        }
    }
    None
}

/// Windows has no measured footprint yet (see the field's platform table):
/// the stub reports a defined zero rather than an unread member, so the
/// missing-reading gate stays macOS/Linux semantics.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_footprint(_pid: u32) -> Option<u64> {
    Some(0)
}

#[derive(Debug)]
pub struct ProcessResourceMonitor {
    /// Kept across queries so CPU% has a delta window to compare against.
    system: Mutex<System>,
    sweep: Mutex<Sweep>,
    /// PIDs observed at least once; the first observation of a tree reports
    /// `cpu_percent: None` instead of a fake 0%.
    seen: Mutex<HashSet<Pid>>,
    /// Cache window for one sweep. Tests shorten it to force fresh sweeps.
    sweep_ttl: Duration,
}

impl Default for ProcessResourceMonitor {
    fn default() -> Self {
        Self {
            system: Mutex::new(System::new()),
            sweep: Mutex::new(Sweep::default()),
            seen: Mutex::new(HashSet::new()),
            sweep_ttl: SWEEP_CACHE_TTL,
        }
    }
}

impl ProcessResourceMonitor {
    /// Async wrapper for `sample_trees`: the sweep is a synchronous
    /// full-process refresh (sysinfo walking every entry in /proc or sysctl),
    /// so it must run on the blocking pool — inline it would stall the whole
    /// executor, timers included, for the duration of the walk. An empty
    /// result on join failure (runtime shutting down) is fine: samples are
    /// advisory metadata.
    pub async fn sample_trees_detached(
        monitor: std::sync::Arc<Self>,
        root_pids: Vec<u32>,
    ) -> HashMap<u32, ProcessResourceSample> {
        tokio::task::spawn_blocking(move || monitor.sample_trees(&root_pids))
            .await
            .unwrap_or_default()
    }

    /// Snapshot the process trees rooted at `root_pids`. Roots whose process
    /// no longer exists are absent from the result; callers treat that as
    /// "no process info" (disconnected or exited).
    pub fn sample_trees(&self, root_pids: &[u32]) -> HashMap<u32, ProcessResourceSample> {
        let wanted: HashSet<u32> = root_pids.iter().copied().collect();
        if wanted.is_empty() {
            return HashMap::new();
        }

        {
            let sweep = self.sweep.lock().unwrap();
            let fresh = sweep.at.is_some_and(|at| at.elapsed() < self.sweep_ttl)
                && wanted.iter().all(|pid| sweep.by_pid.contains_key(pid));
            if fresh {
                return wanted
                    .iter()
                    .filter_map(|pid| sweep.by_pid.get(pid).cloned())
                    .map(|sample| (sample.pid, sample))
                    .collect();
            }
        }

        let fresh = self.sweep_all(&wanted);
        *self.sweep.lock().unwrap() = Sweep {
            at: Some(Instant::now()),
            by_pid: fresh.clone(),
        };
        fresh
    }

    /// One sweep: refresh all processes, build the parent→children map, then
    /// aggregate each requested tree.
    fn sweep_all(&self, wanted: &HashSet<u32>) -> HashMap<u32, ProcessResourceSample> {
        let mut system = self.system.lock().unwrap();
        let mut children_of: HashMap<Pid, Vec<Pid>> = HashMap::new();
        system.refresh_processes(ProcessesToUpdate::All, true);
        for (pid, process) in system.processes() {
            if let Some(parent) = process.parent() {
                children_of.entry(parent).or_default().push(*pid);
            }
        }

        let mut seen = self.seen.lock().unwrap();
        let mut result = HashMap::new();
        for root_u32 in wanted {
            let root = Pid::from_u32(*root_u32);
            let Some(root_process) = system.process(root) else {
                continue;
            };
            let mut tree = ProcessResourceSample {
                pid: *root_u32,
                cpu_percent: Some(0.0),
                rss_bytes: 0,
                footprint_bytes: 0,
                uptime_secs: root_process.run_time(),
                child_pids: Vec::new(),
                member_pids: Vec::new(),
                unread_member_pids: Vec::new(),
            };
            let mut newly_seen = false;
            let mut stack = vec![root];
            let mut walked = HashSet::new();
            while let Some(pid) = stack.pop() {
                if !walked.insert(pid) {
                    continue;
                }
                let Some(process) = system.process(pid) else {
                    // Enumerated through the parent map but gone before its
                    // own read: the totals miss this member, so say so.
                    tree.unread_member_pids.push(pid.as_u32());
                    continue;
                };
                newly_seen |= seen.insert(pid);
                tree.cpu_percent = tree
                    .cpu_percent
                    .map(|sum| sum + f64::from(process.cpu_usage()));
                tree.rss_bytes += process.memory();
                match process_footprint(pid.as_u32()) {
                    Some(bytes) => tree.footprint_bytes += bytes,
                    None => tree.unread_member_pids.push(pid.as_u32()),
                }
                let mut children = children_of.get(&pid).cloned().unwrap_or_default();
                children.sort_unstable();
                children.dedup();
                if pid == root {
                    tree.child_pids = children.iter().map(|pid| pid.as_u32()).collect();
                }
                stack.extend(children);
            }
            tree.member_pids = walked.iter().map(|pid| pid.as_u32()).collect();
            tree.member_pids.sort_unstable();
            tree.unread_member_pids.sort_unstable();
            if newly_seen {
                tree.cpu_percent = None;
            }
            result.insert(*root_u32, tree);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sample a real child process (`sleep`) we spawned ourselves: the tree
    /// must exist, own its RSS, and the second sample must carry a CPU value.
    #[tokio::test]
    async fn samples_a_live_child_process_tree() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id().expect("pid before wait");

        let mut monitor = ProcessResourceMonitor::default();
        let first = monitor.sample_trees(&[pid]).remove(&pid).expect("tree");
        assert_eq!(first.pid, pid);
        assert_eq!(first.cpu_percent, None, "first observation has no window");
        assert!(first.rss_bytes > 0, "RSS must be non-zero");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert!(
            first.footprint_bytes > 0,
            "footprint must be measured on this platform"
        );
        assert!(first.uptime_secs < 30);
        // The walk must account for every member it aggregated: the live
        // root is enumerated and read, nobody is missing from the totals.
        assert_eq!(first.member_pids, vec![pid], "the root is the only member");
        assert!(
            first.unread_member_pids.is_empty(),
            "a live tree must have no unread members: {:?}",
            first.unread_member_pids
        );

        // Second sample (cache bypassed): the delta window exists, CPU
        // becomes a real value.
        monitor.sweep_ttl = std::time::Duration::ZERO;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let second = monitor.sample_trees(&[pid]).remove(&pid).expect("tree");
        assert!(
            second.cpu_percent.is_some_and(|cpu| cpu >= 0.0),
            "second sample must report CPU: {:?}",
            second.cpu_percent
        );

        // A made-up PID maps to nothing.
        assert!(
            !monitor
                .sample_trees(&[u32::MAX - 1])
                .contains_key(&(u32::MAX - 1)),
            "dead PID must be absent"
        );

        let _ = child.kill().await;
    }

    /// A wrapper that keeps a live grandchild: tree aggregation must include
    /// it (`sh -c` with a backgrounded child + wait defeats the exec shortcut
    /// single-command shells use). The child is forked asynchronously, so the
    /// tree is polled until it appears.
    #[tokio::test]
    async fn aggregates_wrapper_descendants() {
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 30 & wait")
            .spawn()
            .expect("spawn wrapper");
        let pid = child.id().expect("pid before wait");

        let mut monitor = ProcessResourceMonitor::default();
        monitor.sweep_ttl = std::time::Duration::ZERO;
        let mut tree = None;
        for _ in 0..40 {
            let sample = monitor.sample_trees(&[pid]).remove(&pid).expect("tree");
            if !sample.child_pids.is_empty() {
                tree = Some(sample);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let tree = tree.expect("wrapper must report its children eventually");
        assert!(tree.rss_bytes > 0);

        let _ = child.kill().await;
    }
}
