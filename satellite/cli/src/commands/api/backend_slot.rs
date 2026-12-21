//! The gateway backend slot and its unwind bookkeeping. The struct's fields
//! are readable ONLY inside this module: every reader outside — production
//! or test — takes [`GatewayBackendSlot::observe`], the slot's sole
//! adjudicated read. Enclosing the fields is what makes a two-read fallback
//! (wait for a signal, then fetch `runtime` again in a second access) fail
//! to compile instead of silently reopening the window between the reads.

use std::sync::Arc;

/// Completion signal of a failed launch's mount unwind: the harvester hands
/// the restored runtime back and records the signal in the slot; readers of
/// that runtime (coverage checks, lifecycle changes) wait for the signal
/// outside the lock before trusting the mount table. The unwind task holds
/// no reader locks, so it always progresses on its own.
#[derive(Default)]
pub(super) struct UnwindSignal {
    done: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl UnwindSignal {
    pub(super) fn complete(&self) {
        self.done
            .store(true, std::sync::atomic::Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Waits until `complete` — registers for the wakeup BEFORE checking the
    /// flag, so a completion that races the loop cannot strand the waiter
    /// (tokio's `notify_waiters` wakes only registered waiters).
    pub(super) async fn wait(&self) {
        loop {
            tokio::pin! {
                let notified = self.notify.notified();
            }
            notified.as_mut().enable();
            if self.done.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }
}

/// The unwind a failed reuse-launch still owes its restored runtime. Readers
/// must observe the restored backend only after this finishes: the mount it
/// deletes must not be adopted as covered, and a lifecycle change must not
/// verify against a mount that is about to vanish.
struct PendingUnwind {
    /// The runtime the unwinding targets: readers wait only while THIS Arc
    /// is still the slot's runtime (a committed candidate built fresh is
    /// unaffected by the old table).
    target: Arc<crate::commands::gateway_cmd::GatewayRuntime>,
    signal: Arc<UnwindSignal>,
}

/// What a single slot acquisition hands a reader: the runtime to serve, the
/// signal of an unwind that is still deleting from that runtime, or nothing.
pub(super) enum BackendObservation {
    Ready(Arc<crate::commands::gateway_cmd::GatewayRuntime>),
    Unwinding(Arc<UnwindSignal>),
    Absent,
}

/// The backend slot plus what a still-uncommitted launch displaced. A child
/// reaches its backend only through this slot, so a launch must publish its
/// candidate before the proxy can bind — and one that never becomes ready
/// gives the displaced runtime back instead of leaving its own half-built
/// state in the slot.
#[derive(Default)]
pub(super) struct GatewayBackendSlot {
    runtime: Option<Arc<crate::commands::gateway_cmd::GatewayRuntime>>,
    /// Bumped on every launch registration *and* on every terminal verdict
    /// (commit or restore). A watcher retires or restores only against the
    /// generation it launched, so a stale observer can neither undo a newer
    /// launch's registration nor double-consume a resolved generation.
    generation: u64,
    /// The runtime the pending launch displaced: retired when the launch
    /// becomes ready, restored when it fails or is stopped before that.
    displaced: Option<Arc<crate::commands::gateway_cmd::GatewayRuntime>>,
    /// Agent scopes a launch hot-added to a *reused* runtime — the same Arc
    /// the slot already held. Commit keeps them; a non-ready terminal must
    /// unwind them, because "restoring" that runtime is a pointer no-op and
    /// the launch's additions would otherwise keep serving (shadowing the
    /// clients' own mounts behind launch-owned paths).
    pending_added: Option<(u64, Vec<String>)>,
    /// The in-flight unwind of the last restored launch (see PendingUnwind).
    pending_unwind: Option<PendingUnwind>,
}

impl GatewayBackendSlot {
    /// What one lock acquisition sees. `Unwinding` takes precedence over the
    /// runtime it targets: taking the object is the adjudication point, so a
    /// reader that arrives while a failed launch's unwind is still deleting
    /// from the table receives the signal instead of the half-unwound
    /// runtime — it waits outside the lock and re-enters. Only an
    /// acquisition that sees no in-flight unwind may take the runtime. This
    /// is the slot's only read path: no bypass accessor exists for a reader
    /// to skip the adjudication.
    pub(super) fn observe(&self) -> BackendObservation {
        if let Some(signal) = self.in_flight_unwind() {
            return BackendObservation::Unwinding(signal);
        }
        match self.runtime.clone() {
            Some(runtime) => BackendObservation::Ready(runtime),
            None => BackendObservation::Absent,
        }
    }

    /// Publish the verified candidate, keeping what it displaced. `added`
    /// lists the agent scopes this launch mounted on a runtime the slot
    /// already held (empty for a fresh build, whose mounts die with it).
    /// Returns the launch's generation for the ready/failure bookkeeping.
    pub(super) fn register(
        &mut self,
        candidate: Arc<crate::commands::gateway_cmd::GatewayRuntime>,
        added: Vec<String>,
    ) -> u64 {
        self.generation += 1;
        self.displaced = self.runtime.take();
        self.runtime = Some(candidate);
        self.pending_added = (!added.is_empty()).then(|| (self.generation, added));
        self.generation
    }

    /// The launch became ready: its state is the committed one and whatever
    /// it displaced is retired. Bumping the generation makes the commit
    /// consume it: a late same-generation restore (or commit) is a no-op, so
    /// commit and restore are mutually exclusive per launch. A stale
    /// generation is ignored.
    pub(super) fn commit(&mut self, generation: u64) {
        if self.generation == generation {
            self.displaced = None;
            self.pending_added = None;
            // A committed candidate built fresh never sees the old mount
            // table; a reuse-commit serves the very Arc the unwind targets,
            // so the pending unwind stays until it finishes.
            if let Some(pending) = &self.pending_unwind {
                if self
                    .runtime
                    .as_ref()
                    .is_none_or(|runtime| !Arc::ptr_eq(runtime, &pending.target))
                {
                    self.pending_unwind = None;
                }
            }
            self.generation += 1;
        }
    }

    /// The launch failed before readiness: hand the displaced runtime back.
    /// The candidate dies here — its child is gone. The returned mounts are
    /// the ones this launch hot-added to a reused runtime; the caller must
    /// unwind them from the returned runtime (it *is* the restored one), or
    /// the launch's additions would keep serving after the failure. The
    /// returned signal is recorded in the slot and completed by the unwind;
    /// readers of the restored backend wait for it first. A stale
    /// generation or an already-consumed verdict returns `None`.
    pub(super) fn restore(
        &mut self,
        generation: u64,
    ) -> Option<(
        Arc<crate::commands::gateway_cmd::GatewayRuntime>,
        Vec<String>,
        Arc<UnwindSignal>,
    )> {
        if self.generation != generation {
            return None;
        }
        self.runtime = self.displaced.take();
        self.generation += 1;
        let runtime = self.runtime.clone()?;
        let added = match self.pending_added.take() {
            Some((added_generation, added)) if added_generation == generation => added,
            _ => Vec::new(),
        };
        let signal = Arc::new(UnwindSignal::default());
        if added.is_empty() {
            // Nothing to unwind: the restored backend is byte-identical to
            // what it served before. Completing the signal here keeps a
            // settle-wait for a no-op restore from ever being recorded.
            signal.complete();
        } else {
            self.pending_unwind = Some(PendingUnwind {
                target: Arc::clone(&runtime),
                signal: Arc::clone(&signal),
            });
        }
        Some((runtime, added, signal))
    }

    /// The unwind whose target is still this slot's runtime, if one is in
    /// flight — the signal readers wait on before trusting the mount table.
    pub(super) fn in_flight_unwind(&self) -> Option<Arc<UnwindSignal>> {
        self.pending_unwind.as_ref().filter(|pending| {
            self.runtime
                .as_ref()
                .is_some_and(|runtime| Arc::ptr_eq(runtime, &pending.target))
        }).map(|pending| Arc::clone(&pending.signal))
    }

    /// The unwind completed: drop the slot's record when it is this one.
    pub(super) fn finish_unwind(&mut self, signal: &Arc<UnwindSignal>) {
        if self
            .pending_unwind
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(&pending.signal, signal))
        {
            self.pending_unwind = None;
        }
    }
}
