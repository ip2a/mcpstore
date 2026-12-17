//! Test-only write faults for the connection-lifecycle regressions: a
//! single armed fault, consumed by the first matching write at the KV
//! facade. Tests arm exactly one fault, run the scenario, and clear the
//! hook afterwards — production code never sees this module.

use std::sync::Mutex;
use std::time::Duration;

use super::{KvError, Result};

/// Where a fault lands: kind is the facade ("entity" / "relation" / "event"
/// / "state"), write_type the collection's source type, and the two
/// `contains` fields match key and serialized value (empty = any). State
/// writes are told apart by value so a fault can target one event (e.g. the
/// failure write) without stalling unrelated state traffic. The consumed-once
/// fault is process-global, so tests must scope `key_contains` to their own
/// instance id — a broad matcher would let any concurrent test's write
/// consume the fault first.
#[derive(Debug, Clone)]
pub(crate) struct WriteFault {
    pub kind: &'static str,
    pub write_type: &'static str,
    pub key_contains: String,
    pub value_contains: String,
    pub action: FaultAction,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FaultAction {
    /// Fail the first matching write.
    Error,
    /// Hold the first matching write for `ms` before letting it through.
    Delay(u64),
}

static FAULT: Mutex<Option<WriteFault>> = Mutex::new(None);

pub(crate) fn arm(fault: WriteFault) {
    *FAULT.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(fault);
}

pub(crate) fn clear() {
    *FAULT.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Applied first thing by every write facade: consumes and executes a
/// matching armed fault (sleep for a delay, error for an error), leaves
/// non-matching faults armed untouched.
pub(crate) async fn fault_gate(
    kind: &str,
    write_type: &str,
    key: &str,
    value: &serde_json::Value,
) -> Result<()> {
    let fault = {
        let mut guard = FAULT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(fault) = guard.as_ref() else {
            return Ok(());
        };
        if fault.kind != kind
            || fault.write_type != write_type
            || !key.contains(&fault.key_contains)
            || (!fault.value_contains.is_empty()
                && !serde_json::to_string(value)
                    .unwrap_or_default()
                    .contains(&fault.value_contains))
        {
            return Ok(());
        }
        guard.take().expect("fault checked above").action
    };
    match fault {
        FaultAction::Delay(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        FaultAction::Error => {
            return Err(KvError::Store(format!(
                "test fault: {kind} write to {write_type}/{key} failed"
            )));
        }
    }
    Ok(())
}
