//! Internal gateway mount ledger. Legacy records may include a document path,
//! name, URL and scope override. None confer ownership of a client document or
//! another scope: the only mount for a client is `/mcp/<id>` on its own scope.

use crate::{Error, FailureCode, Result, ScopeRef};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ExposeConfig {
    pub session_state: bool,
    pub tool: bool,
    pub prompt: bool,
    pub resource: bool,
    pub openapi: bool,
    pub service: bool,
    pub kv: bool,
    pub search: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WiredEntry {
    pub client_id: String,
    pub applied_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expose: Option<ExposeConfig>,
}

impl WiredEntry {
    pub fn scope(&self) -> ScopeRef {
        ScopeRef::Agent {
            agent_id: self.client_id.clone(),
        }
    }

    pub fn effective_expose(&self) -> ExposeConfig {
        self.expose.clone().unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WiredState {
    #[serde(default)]
    pub entries: Vec<WiredEntry>,
}

pub fn load_wired_state(path: &Path) -> Result<WiredState> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!("Failed to parse {}: {error}", path.display()),
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(WiredState::default()),
        Err(error) => Err(Error::new(
            FailureCode::Internal,
            format!("Failed to read {}: {error}", path.display()),
        )),
    }
}

fn save_wired_state(path: &Path, state: &WiredState) -> Result<()> {
    let body = serde_json::to_vec_pretty(state)
        .map_err(|error| Error::new(FailureCode::Internal, error.to_string()))?;
    let temp = path.with_extension("mcpstore-tmp");
    fs::write(&temp, body)
        .and_then(|_| fs::rename(&temp, path))
        .map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!("Failed to save {}: {error}", path.display()),
            )
        })
}

/// Register the mount, independent of the existence or format of any client file.
/// Callers serialize lifecycle changes against gateway start and plugin deletion.
pub fn wire_gateway(client_id: &str, path: &Path) -> Result<WiredEntry> {
    let mut state = load_wired_state(path)?;
    if let Some(index) = state
        .entries
        .iter()
        .position(|entry| entry.client_id == client_id)
    {
        return Ok(state.entries.swap_remove(index));
    }
    let entry = WiredEntry {
        client_id: client_id.to_owned(),
        applied_at_unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        expose: None,
    };
    state.entries.push(entry);
    save_wired_state(path, &state)?;
    Ok(state.entries.pop().expect("just inserted"))
}

/// Forget only the mount. In particular, never follow a legacy document path.
pub fn unwire_gateway(client_id: &str, path: &Path) -> Result<Option<WiredEntry>> {
    let mut state = load_wired_state(path)?;
    let Some(index) = state
        .entries
        .iter()
        .position(|entry| entry.client_id == client_id)
    else {
        return Ok(None);
    };
    let entry = state.entries.remove(index);
    save_wired_state(path, &state)?;
    Ok(Some(entry))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_activation_and_deactivation_ignore_external_document_and_scope_override() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let document = dir.join("client.json");
        let body = br#"{"mcpServers":{"mcpstore":{"url":"hand-edited"}}}"#;
        fs::write(&document, body).unwrap();
        let ledger = dir.join("gateway-wired.json");
        let old = serde_json::json!({"entries":[{"client_id":"alpha", "name":"mcpstore", "path":document,
            "url":"http://old/mcp", "applied_at_unix_ms":1,"scope":{"type":"store"}}]});
        fs::write(&ledger, old.to_string()).unwrap();
        let entry = unwire_gateway("alpha", &ledger).unwrap().unwrap();
        assert_eq!(
            entry.scope(),
            ScopeRef::Agent {
                agent_id: "alpha".into()
            }
        );
        assert!(load_wired_state(&ledger).unwrap().entries.is_empty());
        wire_gateway("alpha", &ledger).unwrap();
        assert_eq!(fs::read(&document).unwrap(), body);
        assert!(!document.with_extension("mcpstore-bak").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
