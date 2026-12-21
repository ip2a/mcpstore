use std::sync::Arc;

use crate::auth::AuthCoordinator;
use crate::config::ConfigManager;
use crate::registry::ServiceRegistry;
use crate::state::ServiceStateManager;

pub(crate) struct ControlPlane {
    pub(crate) config_manager: ConfigManager,
    pub(crate) registry: ServiceRegistry,
    pub(crate) auth: AuthCoordinator,
    pub(crate) state: Arc<ServiceStateManager>,
    /// Mutex to serialize load_from_db passes (startup hydration, manual reload,
    /// periodic reconcile) against each other; readers stay lock-free — the
    /// registry swap is their atomicity barrier.
    pub(crate) refresh_mutex: tokio::sync::Mutex<()>,
    /// Per-binding serial ownership domain: the declare mutation section and
    /// the committed-removal sweep of the same (service, scope) take the same
    /// mutex, so a re-declare can never interleave with a teardown between
    /// its ownership proof and its deletes (or the reverse). Entries are
    /// bounded by the number of distinct bindings ever touched in this
    /// process; they are never removed.
    pub(crate) binding_scope_locks:
        std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl ControlPlane {
    /// Clone the serial-section lock for one (service, scope) binding. Hold
    /// the guard across the whole section whose ownership proof and whose
    /// writes must stay atomic against the binding's other writer (declare
    /// vs. committed-removal sweep).
    pub(crate) fn binding_scope_lock(
        &self,
        service_name: &str,
        scope: &crate::identity::ScopeRef,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let key = match scope {
            crate::identity::ScopeRef::Store => format!("{service_name}:store"),
            crate::identity::ScopeRef::Agent { agent_id } => {
                format!("{service_name}:agent:{agent_id}")
            }
        };
        let mut locks = self
            .binding_scope_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

mod auth;
mod config;
mod connection;
mod mutation;
mod scope;
mod session;
