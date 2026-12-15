//! Directory listing for the panel-local path browser (plugin upload and
//! similar pickers). Lists immediate subdirectories of an absolute path;
//! defaults to the user's home directory when no path is given.

use std::path::PathBuf;
use std::sync::Arc;

use super::envelope::{success, ApiError, ApiResult};
use super::PanelCtx;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
pub(super) struct DirectoryQuery {
    path: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct McpfsListQuery {
    scope: String,
    path: Option<String>,
}

/// Listing for the mcpfs snapshot browser: the same envelope as
/// `/filesystem/directories`, but entries come from the publish manifest, so
/// files are listed too, and navigation cannot leave the published root.
pub(super) async fn mcpfs_list(Query(query): Query<McpfsListQuery>) -> ApiResult {
    let scope = match query.scope.as_str() {
        "store" => mcpstore::ScopeRef::Store,
        "" => return Err(ApiError::invalid_request("Missing scope")),
        other => mcpstore::ScopeRef::Agent {
            agent_id: other.to_string(),
        },
    };
    let listing = tokio::task::spawn_blocking(move || {
        super::super::fs::snapshot_listing(&scope, query.path.as_deref())
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
    .map_err(ApiError::invalid_request)?;
    Ok(success(
        "Published directory listing fetched successfully",
        listing,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ManagementRequest {
    scope: String,
    action: String,
}

fn managed_scope(id: String) -> Result<mcpstore::ScopeRef, ApiError> {
    match id.as_str() {
        "store" => Ok(mcpstore::ScopeRef::Store),
        "" => Err(ApiError::invalid_request("Missing scope")),
        _ => Ok(mcpstore::ScopeRef::Agent { agent_id: id }),
    }
}

pub(super) async fn mcpfs_status(Query(query): Query<McpfsListQuery>) -> ApiResult {
    let scope = managed_scope(query.scope)?;
    let status = tokio::task::spawn_blocking(move || super::super::fs::management_status(&scope))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .map_err(ApiError::invalid_request)?;
    Ok(success("Publication status", status))
}

pub(super) async fn mcpfs_manage(
    State(state): State<Arc<super::ApiState>>,
    axum::Json(request): axum::Json<ManagementRequest>,
) -> ApiResult {
    let scope = managed_scope(request.scope)?;
    // refresh/reset/publish all read the surface back from the gateway's
    // fs-catalog; make sure a gateway serving this scope is up first. delete
    // is purely local and needs nothing.
    if request.action != "delete" {
        super::client::ensure_scope_gateway(&state, &scope).await?;
    }
    let mount = if request.action == "publish" {
        let gateway = state
            .gateway
            .lock()
            .map_err(|_| ApiError::internal("Gateway unavailable"))?;
        let process = gateway
            .as_ref()
            .ok_or_else(|| ApiError::invalid_request("Start the gateway before publishing"))?;
        let mut url = url::Url::parse(&process.descriptor.url)
            .map_err(|e| ApiError::internal(e.to_string()))?;
        if matches!(url.host_str(), Some("0.0.0.0" | "[::]")) {
            url.set_host(Some("localhost"))
                .map_err(|e| ApiError::internal(e.to_string()))?;
        }
        if let mcpstore::ScopeRef::Agent { agent_id } = &scope {
            url.set_path("/mcp");
            url.path_segments_mut()
                .map_err(|_| ApiError::invalid_request("Invalid gateway URL"))?
                .push(agent_id);
        }
        Some(url.to_string())
    } else {
        None
    };
    // Snapshot assembly uses thread-local buffers; keep it off the HTTP worker.
    tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?
            .block_on(super::super::fs::manage_scope(
                scope,
                &request.action,
                mount,
            ))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(ApiError::invalid_request)?;
    Ok(success("Publication updated", json!({})))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// A path of the shape `~`, `~/` or `~/...` — what the panel's path browser
/// carries for the user's own directories, since the browser cannot know the
/// panel host's home. Expand it here; the result is absolute.
fn expand_home(requested: &str) -> Result<PathBuf, ApiError> {
    let rest = match requested.strip_prefix('~') {
        Some(rest) => rest,
        None => return Ok(PathBuf::from(requested)),
    };
    let Some(home) = home_dir() else {
        return Err(ApiError::invalid_request(
            "The panel host has no home directory to expand ~ with.",
        ));
    };
    let rest = rest.trim_start_matches(['/', '\\']);
    Ok(home.join(rest))
}

fn directory_listing(requested_path: Option<&str>) -> Result<Value, ApiError> {
    let requested = requested_path
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let candidate = match requested {
        Some(path) => expand_home(path)?,
        None => home_dir().unwrap_or_else(|| PathBuf::from(".")),
    };

    let path = candidate.canonicalize().map_err(|error| {
        ApiError::invalid_request(format!(
            "Cannot access directory {}: {error}",
            candidate.display()
        ))
    })?;
    if !path.is_dir() {
        return Err(ApiError::invalid_request(format!(
            "Path is not a directory: {}",
            path.display()
        )));
    }

    let mut directories = std::fs::read_dir(&path)
        .map_err(|error| ApiError::internal(format!("Cannot read directory: {error}")))?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let entry_path = entry.path();
            entry_path.is_dir().then(|| {
                json!({
                    "name": entry.file_name().to_string_lossy(),
                    "path": entry_path.to_string_lossy(),
                })
            })
        })
        .collect::<Vec<_>>();
    directories.sort_by(|left, right| {
        let left_name = left["name"].as_str().unwrap_or_default();
        let right_name = right["name"].as_str().unwrap_or_default();
        left_name
            .to_lowercase()
            .cmp(&right_name.to_lowercase())
            .then_with(|| left_name.cmp(right_name))
    });

    Ok(json!({
        "path": path.to_string_lossy(),
        "parent": path.parent().map(|parent| parent.to_string_lossy()),
        "directories": directories,
    }))
}

pub(super) async fn directories_list<T: PanelCtx>(
    State(_state): State<Arc<T>>,
    Query(query): Query<DirectoryQuery>,
) -> ApiResult {
    let listing = directory_listing(query.path.as_deref())?;
    Ok(success("Directory listing fetched successfully", listing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_with_no_tilde_is_taken_as_it_is() {
        let path = expand_home("/Volumes/data").unwrap();
        assert_eq!(path, PathBuf::from("/Volumes/data"));
        assert!(path.is_absolute());
    }

    #[test]
    fn a_tilde_expands_to_the_home_directory() {
        let Some(home) = home_dir() else { return };
        assert_eq!(expand_home("~").unwrap(), home);
        assert_eq!(expand_home("~/").unwrap(), home);
        assert_eq!(
            expand_home("~/.mcpstore/mcpfs/store").unwrap(),
            home.join(".mcpstore/mcpfs/store")
        );
    }

    #[test]
    fn a_tilde_in_the_middle_of_a_path_is_not_a_home_prefix() {
        let path = expand_home("/tmp/~user").unwrap();
        assert_eq!(path, PathBuf::from("/tmp/~user"));
    }
}
