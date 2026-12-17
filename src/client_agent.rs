//! Client-to-agent binding: tracks which client owns which agent scope.
//!
//! The binding is the durable empty scope registration for an activated client.
//! Deactivation keeps it; uninstall removes the binding and its dedicated scope.

use crate::{Error, FailureCode, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientAgentBinding {
    pub agent_id: String,
    pub created_at_unix_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClientAgentRegistry {
    #[serde(default)]
    pub bindings: HashMap<String, ClientAgentBinding>,
}

/// An exclusive advisory lock on one binding registry, held across a whole
/// read-plan-write-commit-compensate sequence. Every writer that mutates the
/// registry — the panel activation commit, the public SDK binding helpers,
/// registry saves (imports, deletes) — takes THIS lock around its full
/// sequence, so an independent writer can never land between a snapshot, its
/// verification and the overwrite. The lock lives on a stable sibling path
/// (`.mcpstore-lock`): the registry file itself is replaced by renames, so
/// locking it would not serialize anything. Cross-process by `flock`
/// (released by the OS if a holder dies); within one process there is no
/// nesting by construction — the lock-free primitives
/// ([`write_client_agent_binding_from`], [`save_client_agent_registry_bytes`],
/// [`plan_client_agent_binding_from`]) are only called from code that
/// already holds the lock.
pub struct RegistryLockGuard(fs::File);

impl Drop for RegistryLockGuard {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// Take the registry's writer lock (blocking: a competing writer finishes
/// its whole sequence first, then this caller proceeds on fresh state).
pub fn lock_client_agent_registry(registry_path: &Path) -> Result<RegistryLockGuard> {
    let lock_path = registry_path.with_extension("mcpstore-lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!("Failed to open {}: {error}", lock_path.display()),
            )
        })?;
    fs2::FileExt::lock_exclusive(&file).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!(
                "another writer is holding the binding registry lock at {}: {error}",
                lock_path.display()
            ),
        )
    })?;
    Ok(RegistryLockGuard(file))
}

pub fn load_client_agent_registry(path: &Path) -> Result<ClientAgentRegistry> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!("Failed to parse {}: {error}", path.display()),
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(ClientAgentRegistry::default())
        }
        Err(error) => Err(Error::new(
            FailureCode::Internal,
            format!("Failed to read {}: {error}", path.display()),
        )),
    }
}

pub fn save_client_agent_registry(path: &Path, registry: &ClientAgentRegistry) -> Result<()> {
    let _lock = lock_client_agent_registry(path)?;
    let body = serde_json::to_vec_pretty(registry)
        .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?;
    save_client_agent_registry_bytes(path, &body)
}

/// Persist exact registry bytes via a tmp+rename atomic replace. The
/// bytes-level half of [`save_client_agent_registry`]: the snapshot-derived
/// binding write needs the exact bytes it committed, so its compensation can
/// verify the file still holds them before rolling back. LOCK-FREE
/// primitive: the caller holds [`lock_client_agent_registry`] across its
/// whole sequence.
fn save_client_agent_registry_bytes(path: &Path, body: &[u8]) -> Result<()> {
    let temp = path.with_extension("mcpstore-tmp");
    fs::write(&temp, body).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("Failed to write {}: {error}", temp.display()),
        )
    })?;
    fs::rename(&temp, path).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("Failed to rename {}: {error}", path.display()),
        )
    })
}

/// The binding decision for an already-loaded registry: `Some` hands back the
/// agent_id to write, `None` means an already-correct binding. The path-based
/// [`plan_client_agent_binding`] re-loads the file; this core lets a
/// multi-file commit plan, back up and write from ONE snapshot, so an
/// independent writer committing between those steps is never planned over
/// and never rolled back to a stale version.
pub fn plan_client_agent_binding_from(
    registry: &ClientAgentRegistry,
    client_id: &str,
) -> Option<String> {
    if registry
        .bindings
        .get(client_id)
        .is_some_and(|binding| binding.agent_id == client_id)
    {
        None
    } else {
        Some(client_id.to_string())
    }
}

/// Decide whether `client_id` still needs its binding written: `Some` hands
/// back the binding to write, `None` means an already-correct binding. A
/// caller about to run a multi-file commit uses this BEFORE preparing any
/// backup — a no-change client must not fail because backup preparation is
/// obstructed, and must not leave a backup behind at all.
pub fn plan_client_agent_binding(registry_path: &Path, client_id: &str) -> Result<Option<String>> {
    Ok(plan_client_agent_binding_from(
        &load_client_agent_registry(registry_path)?,
        client_id,
    ))
}

/// Persist the binding on top of the snapshot the caller planned from — no
/// reload: the written bytes derive from the same version the backup holds.
/// Returns the exact bytes persisted, so the commit can verify during
/// compensation that the file still holds them before swapping the backup
/// back (an independent writer must never be rolled over). LOCK-FREE
/// primitive: the caller holds [`lock_client_agent_registry`] across its
/// whole sequence (plan, backup, verify, write, ledger, compensate).
pub fn write_client_agent_binding_from(
    registry_path: &Path,
    registry: &ClientAgentRegistry,
    client_id: &str,
    agent_id: &str,
) -> Result<Vec<u8>> {
    let mut updated = registry.clone();
    updated.bindings.insert(
        client_id.to_string(),
        ClientAgentBinding {
            agent_id: agent_id.to_string(),
            created_at_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        },
    );
    let body = serde_json::to_vec_pretty(&updated)
        .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?;
    save_client_agent_registry_bytes(registry_path, &body)?;
    Ok(body)
}

/// Persist the binding [`plan_client_agent_binding`] decided on. The save is
/// tmp+rename atomic; a failure leaves the registry untouched. Public so a
/// caller driving the two-phase commit — plan, back up, then write — can
/// hold the backup window between the decision and the persistence;
/// [`ensure_client_agent_binding`] stays the one-call shape.
pub fn write_client_agent_binding(registry_path: &Path, client_id: &str, agent_id: &str) -> Result<()> {
    let _lock = lock_client_agent_registry(registry_path)?;
    let registry = load_client_agent_registry(registry_path)?;
    write_client_agent_binding_from(registry_path, &registry, client_id, agent_id).map(|_| ())
}

/// Get or assign an agent_id for a client. If the client has no binding yet,
/// creates one with agent_id = client_id and persists it. Public SDK shape —
/// unchanged since the binding registry shipped; the modified flag lives on
/// [`ensure_client_agent_binding_checked`].
pub fn ensure_client_agent_binding(registry_path: &Path, client_id: &str) -> Result<String> {
    ensure_client_agent_binding_checked(registry_path, client_id)
        .map(|(agent_id, _modified)| agent_id)
}

/// Same as [`ensure_client_agent_binding`] plus whether the registry was
/// modified: an already-correct binding writes nothing, so a caller rolling
/// a failed multi-file commit back has nothing to undo for it.
pub fn ensure_client_agent_binding_checked(
    registry_path: &Path,
    client_id: &str,
) -> Result<(String, bool)> {
    let _lock = lock_client_agent_registry(registry_path)?;
    let registry = load_client_agent_registry(registry_path)?;
    match plan_client_agent_binding_from(&registry, client_id) {
        None => Ok((client_id.to_owned(), false)),
        Some(agent_id) => {
            write_client_agent_binding_from(registry_path, &registry, client_id, &agent_id)?;
            Ok((agent_id, true))
        }
    }
}

/// A plugin owns only its same-id agent scope, never a shared/custom mount
/// target from an old ledger. Without a binding, a coincidentally named user
/// scope is not evidence of ownership. Drop the binding last for retryability.
pub(crate) async fn delete_client_scope(store: &crate::MCPStore, id: &str) -> Result<()> {
    let path = store
        .config_manager()
        .app_config_path()
        .with_file_name("client-agents.json");
    // Load, edit and save under the writer lock: a concurrent activation or
    // import must never have its just-committed version overwritten by this
    // removal's stale snapshot.
    let _lock = lock_client_agent_registry(&path)?;
    let mut registry = load_client_agent_registry(&path)?;
    let Some(binding) = registry.bindings.remove(id) else {
        return Ok(());
    };
    if binding.agent_id == id && !registry.bindings.values().any(|other| other.agent_id == id) {
        let scope = crate::ScopeRef::Agent {
            agent_id: id.to_owned(),
        };
        store.reset_scope(&scope).await?;
        store.remove_agent_shell(id).await?;
    }
    // This whole sequence already holds the writer lock — persist through the
    // lock-free bytes primitive (the public save would flock AGAIN and
    // self-deadlock on the non-reentrant same-process lock).
    let body = serde_json::to_vec_pretty(&registry)
        .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?;
    save_client_agent_registry_bytes(&path, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deleting_inactive_client_removes_only_its_owned_scope() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let store = crate::MCPStore::setup_with_options(crate::StoreOptions {
            config_path: Some(dir.join("mcp.json").to_string_lossy().into_owned()),
            store: Some(crate::JsonStoreConfig::memory()),
            namespace: Some(uuid::Uuid::new_v4().to_string()),
            ..Default::default()
        })
        .unwrap();
        let bindings = dir.join("client-agents.json");
        ensure_client_agent_binding(&bindings, "alpha").unwrap();
        store.add_service("shared", serde_json::from_value(serde_json::json!({
            "command":"fixture", "_mcpstore": { "scopes": { "store": {}, "agents": { "alpha": {}, "other": {} } } }
        })).unwrap()).await.unwrap();

        // An unrelated user scope has no client binding. Neither it nor the
        // shared definition should be removed, even by a same-name uninstall.
        delete_client_scope(&store, "other").await.unwrap();
        delete_client_scope(&store, "alpha").await.unwrap();
        let scopes = &store.show_config_entry().await.unwrap().mcp_servers["shared"].scopes();
        assert!(scopes.store.is_some());
        assert!(scopes.agents.contains_key("other"));
        assert!(!scopes.agents.contains_key("alpha"));
        assert!(store.find_agent("alpha").await.unwrap().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ensure_binding_creates_and_persists_on_first_call() {
        let path = std::env::temp_dir().join(format!("mcpstore-agent-{}", std::process::id()));
        let (agent_id, modified) = ensure_client_agent_binding_checked(&path, "claude").unwrap();
        assert_eq!(agent_id, "claude");
        assert!(modified, "the first call creates the binding");

        let registry = load_client_agent_registry(&path).unwrap();
        assert_eq!(registry.bindings.len(), 1);
        assert_eq!(registry.bindings["claude"].agent_id, "claude");

        let (again, modified_again) = ensure_client_agent_binding_checked(&path, "claude").unwrap();
        assert_eq!(again, "claude");
        assert!(!modified_again, "an already-correct binding writes nothing");
        let _ = fs::remove_file(path);
    }
}
