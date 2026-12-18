//! Test-only write faults for the connection-lifecycle regressions: armed
//! faults, consumed by the first matching write at the KV facade. Each
//! fault is scoped to one store (namespace) so concurrent tests never steal
//! each other's fault, and the [`ArmedWriteFault`] guard revokes it on
//! drop — panic or early return included. Production code never sees this
//! module.

use std::sync::Mutex;
use std::time::Duration;

use super::layer::KvLayerManager;
use super::{KvError, Result};

/// Per-registration identity: every `arm` call gets a fresh id, and a
/// guard's drop revokes ONLY its own id. Two identical faults armed on the
/// same target therefore outlive the first guard's release.
static NEXT_REGISTRATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_registration() -> u64 {
    NEXT_REGISTRATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Where a fault lands: `store_scope` pins it to one store — the actual
/// manager instance (two independent stores can share a namespace, so the
/// namespace is NOT a store identity), kind is the facade ("entity" /
/// "relation" / "event" / "state"),
/// write_type the collection's source type, and the two `contains` fields
/// match key and serialized value (empty = any). State writes are told
/// apart by value so a fault can target one event (e.g. the failure write)
/// without stalling unrelated state traffic.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WriteFault {
    pub store_scope: u64,
    pub kind: &'static str,
    pub write_type: &'static str,
    pub key_contains: String,
    pub value_contains: String,
    pub action: FaultAction,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FaultAction {
    /// Fail the first matching write, consuming itself.
    Error,
    /// Hold EVERY matching write for `ms` while armed — a persistent outage
    /// a replay loop must outlast, with each held write completing later,
    /// out of order.
    Delay(u64),
}

static FAULTS: Mutex<Vec<(u64, WriteFault)>> = Mutex::new(Vec::new());
/// Read faults: same shapes as write faults, held against the entity
/// read paths — a probe simulating a store wedged at a read arms one of
/// these. Keyed like [`WriteFault`] minus the value match (reads have no
/// outgoing payload to match on).
pub(crate) struct ReadFault {
    pub store_scope: u64,
    pub read_type: &'static str,
    /// `""` matches every key of the read type — a queue read has no
    /// single key.
    pub key_contains: String,
    pub action: FaultAction,
}
static READ_FAULTS: Mutex<Vec<(u64, ReadFault)>> = Mutex::new(Vec::new());
/// Delete faults: separate registry, same shape minus the value match (a
/// delete carries no value). Lets a regression park a verdict's own clear
/// to prove the return path does not wait on it.
static DELETE_FAULTS: Mutex<Vec<(u64, WriteFault)>> = Mutex::new(Vec::new());

/// Which registry an armed fault was written to: the guard's drop must
/// revoke exactly that registration, or a delayed fault outlives the
/// guard and poisons every later read on the same store scope.
#[derive(Debug)]
enum FaultRegistry {
    Write,
    Read,
    Delete,
}

/// An armed fault; dropping the guard revokes ITS OWN registration only,
/// so a test's fault outlives neither the test nor its happy path — while
/// a second guard on an identical fault stays armed.
#[derive(Debug)]
pub(crate) struct ArmedWriteFault(u64, FaultRegistry);

impl Drop for ArmedWriteFault {
    fn drop(&mut self) {
        match self.1 {
            FaultRegistry::Write => {
                FAULTS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .retain(|(registration, _)| registration != &self.0);
            }
            FaultRegistry::Read => {
                READ_FAULTS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .retain(|(registration, _)| registration != &self.0);
            }
            FaultRegistry::Delete => {
                DELETE_FAULTS
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .retain(|(registration, _)| registration != &self.0);
            }
        }
    }
}

/// Arm one scoped fault; hold the returned guard for as long as the fault
/// should stay armed (`drop(_fault)` revokes this registration early).
pub(crate) fn arm(fault: WriteFault) -> ArmedWriteFault {
    let registration = next_registration();
    FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((registration, fault));
    ArmedWriteFault(registration, FaultRegistry::Write)
}

pub(crate) fn arm_read(fault: ReadFault) -> ArmedWriteFault {
    let id = NEXT_REGISTRATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    READ_FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((id, fault));
    ArmedWriteFault(id, FaultRegistry::Read)
}

pub(crate) fn arm_delete(fault: WriteFault) -> ArmedWriteFault {
    let registration = next_registration();
    DELETE_FAULTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((registration, fault));
    ArmedWriteFault(registration, FaultRegistry::Delete)
}

/// Applied first thing by the delete facades: same matching rules as the
/// write gate, minus the value check.
pub(crate) async fn delete_fault_gate(
    layer: &KvLayerManager,
    kind: &str,
    write_type: &str,
    key: &str,
) -> Result<()> {
    let action = {
        let mut guard = DELETE_FAULTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_empty() {
            return Ok(());
        }
        let scope = layer.injection_scope();
        let Some(index) = guard.iter().position(|(_, fault)| {
            fault.store_scope == scope
                && fault.kind == kind
                && fault.write_type == write_type
                && key.contains(&fault.key_contains)
        }) else {
            return Ok(());
        };
        if matches!(guard[index].1.action, FaultAction::Delay(_)) {
            guard[index].1.action.clone()
        } else {
            guard.remove(index).1.action
        }
    };
    match action {
        FaultAction::Delay(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        FaultAction::Error => {
            return Err(KvError::Store(format!(
                "test fault: {kind} delete of {write_type}/{key} failed"
            )));
        }
    }
    Ok(())
}

/// Applied first thing by every write facade: runs the first fault matching
/// this store's namespace and the write's shape — an Error consumes itself
/// (exactly one write fails), a Delay stays armed and holds every matching
/// write for its duration. The emptiness short-circuit keeps the un-faulted
/// path to one lock read.
/// Held at the entity read entry points: [`ReadFault`] matches by scope,
/// entity type and key substring, and applies its action like a write
/// fault (delays are persistent while armed, errors are consume-once).
pub(crate) async fn read_fault_gate(
    layer: &KvLayerManager,
    read_type: &str,
    key: &str,
) -> Result<()> {
    let action = {
        let mut guard = READ_FAULTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_empty() {
            return Ok(());
        }
        let scope = layer.injection_scope();
        let Some(index) = guard.iter().position(|(_, fault)| {
            fault.store_scope == scope
                && fault.read_type == read_type
                && (fault.key_contains.is_empty() || key.contains(&fault.key_contains))
        }) else {
            return Ok(());
        };
        if matches!(guard[index].1.action, FaultAction::Delay(_)) {
            guard[index].1.action.clone()
        } else {
            guard.remove(index).1.action
        }
    };
    match action {
        FaultAction::Delay(ms) => {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok(())
        }
        FaultAction::Error => Err(KvError::Store(format!(
            "rr4 injected {read_type} read fault"
        ))),
    }
}

pub(crate) async fn fault_gate(
    layer: &KvLayerManager,
    kind: &str,
    write_type: &str,
    key: &str,
    value: &serde_json::Value,
) -> Result<()> {
    let action = {
        let mut guard = FAULTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_empty() {
            return Ok(());
        }
        let scope = layer.injection_scope();
        let Some(index) = guard.iter().position(|(_, fault)| {
            fault.store_scope == scope
                && fault.kind == kind
                && fault.write_type == write_type
                && key.contains(&fault.key_contains)
                && (fault.value_contains.is_empty()
                    || serde_json::to_string(value)
                        .unwrap_or_default()
                        .contains(&fault.value_contains))
        }) else {
            return Ok(());
        };
        if matches!(guard[index].1.action, FaultAction::Delay(_)) {
            guard[index].1.action.clone()
        } else {
            guard.remove(index).1.action
        }
    };
    match action {
        FaultAction::Delay(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        FaultAction::Error => {
            return Err(KvError::Store(format!(
                "test fault: {kind} write to {write_type}/{key} failed"
            )));
        }
    }
    Ok(())
}
