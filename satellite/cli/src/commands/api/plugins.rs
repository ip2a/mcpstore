//! Plugin management over HTTP: registry status, the daemon's cached market
//! catalog, detection, install/update/uninstall, enable/disable. The catalog
//! is written only by an explicit refresh (or daemon-start bootstrap); every
//! other call reads the cache. Removing a plugin also removes its dedicated
//! scope and mount, without changing external MCP configuration.

use std::sync::Arc;

use super::envelope::{success, ApiError, ApiResult};
use super::PanelCtx;
use axum::extract::{Path, State};
use serde_json::json;

/// The configured market sources in preference order.
fn market_urls<T: PanelCtx>(state: &T) -> Vec<String> {
    state
        .config_manager()
        .load_app_config_or_default()
        .map(|config| config.plugins.market_urls)
        .unwrap_or_default()
}

/// Registry view: what is installed, enabled, and parseable, with the
/// catalog's fetch time when one is cached.
pub(super) async fn plugins_list<T: PanelCtx>(State(_state): State<Arc<T>>) -> ApiResult {
    let trace = mcpstore::agents::registry::load_trace();
    let catalog_fetched_at = mcpstore::agents::market::load_catalog()
        .ok()
        .map(|catalog| catalog.fetched_at);
    Ok(success(
        "Plugin inventory fetched successfully",
        json!({
            "plugins": mcpstore::agents::registry::registry_report(),
            "last_detect": trace.last_detect,
            "catalog_fetched_at": catalog_fetched_at,
        }),
    ))
}

/// Read the daemon's cached catalog with live install/detection state per
/// entry. Never fetches: an explicit refresh is its own endpoint. A missing
/// cache is an empty listing (not a 500) so the panel can render and prompt
/// a refresh while the market is unreachable or not yet configured.
pub(super) async fn plugins_market<T: PanelCtx>(State(_state): State<Arc<T>>) -> ApiResult {
    let Ok(catalog) = mcpstore::agents::market::load_catalog() else {
        return Ok(success(
            "Plugin catalog is empty; refresh once while the market is reachable",
            json!({
                "plugins": [],
                "catalog_fetched_at": null,
            }),
        ));
    };
    Ok(success(
        "Plugin catalog fetched successfully",
        json!({
            "plugins": mcpstore::agents::market::listings_from(&catalog),
            "catalog_fetched_at": catalog.fetched_at,
        }),
    ))
}

/// Fetch, validate, and cache the catalog from the configured market source.
/// The only writer; every later read serves this snapshot.
pub(super) async fn plugins_market_refresh<T: PanelCtx>(State(state): State<Arc<T>>) -> ApiResult {
    let urls = market_urls(state.as_ref());
    let catalog = mcpstore::agents::market::refresh_catalog(&urls)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        "Plugin catalog refreshed successfully",
        json!({
            "plugins": mcpstore::agents::market::listings_from(&catalog),
            "catalog_fetched_at": catalog.fetched_at,
        }),
    ))
}

/// Detect uninstalled clients on this machine using the catalog's discovery
/// rules. Reports only; nothing is installed.
pub(super) async fn plugins_detect<T: PanelCtx>(State(_state): State<Arc<T>>) -> ApiResult {
    let hits = mcpstore::agents::market::detect().map_err(ApiError::from_store)?;
    Ok(success(
        "Client detection completed",
        json!({ "detected": hits }),
    ))
}

pub(super) async fn plugin_install<T: PanelCtx>(
    State(_state): State<Arc<T>>,
    Path(id): Path<String>,
) -> ApiResult {
    mcpstore::agents::market::install(&id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        &format!("Plugin {id} installed (disabled by default)"),
        json!({ "id": id, "enabled": false }),
    ))
}

/// Replace an installed plugin with the catalog's newer version, keeping its
/// enablement. The old folder is kept on failure.
pub(super) async fn plugin_update<T: PanelCtx>(
    State(_state): State<Arc<T>>,
    Path(id): Path<String>,
) -> ApiResult {
    let plugin_version = mcpstore::agents::market::update(&id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(success(
        &format!("Plugin {id} updated to {plugin_version}"),
        json!({ "id": id, "plugin_version": plugin_version }),
    ))
}

pub(super) async fn plugin_uninstall<T: PanelCtx>(
    State(state): State<Arc<T>>,
    Path(id): Path<String>,
) -> ApiResult {
    if let Some(daemon) = state.daemon_state() {
        super::client::uninstall_client(daemon, &id)
            .await
            .map_err(ApiError::from_store)?;
    } else {
        crate::daemon::client::connect_admin(None)
            .await
            .map_err(ApiError::from_store)?
            .plugin_uninstall(&id)
            .await
            .map_err(ApiError::from_store)?;
        mcpstore::agents::reload();
    }
    Ok(success(
        &format!("Plugin {id} uninstalled"),
        json!({ "id": id }),
    ))
}

pub(super) async fn plugin_enable<T: PanelCtx>(
    State(state): State<Arc<T>>,
    Path(id): Path<String>,
) -> ApiResult {
    if state.daemon_state().is_some() {
        mcpstore::agents::registry::enable(&id).map_err(ApiError::from_store)?;
    } else {
        crate::daemon::client::connect_admin(None)
            .await
            .map_err(ApiError::from_store)?
            .plugin_enable(&id)
            .await
            .map_err(ApiError::from_store)?;
        mcpstore::agents::reload();
    }
    Ok(success(
        &format!("Plugin {id} enabled"),
        json!({ "id": id, "enabled": true }),
    ))
}

pub(super) async fn plugin_disable<T: PanelCtx>(
    State(state): State<Arc<T>>,
    Path(id): Path<String>,
) -> ApiResult {
    if let Some(daemon) = state.daemon_state() {
        super::client::disable_client(daemon, &id)
            .await
            .map_err(ApiError::from_store)?;
    } else {
        crate::daemon::client::connect_admin(None)
            .await
            .map_err(ApiError::from_store)?
            .plugin_disable(&id)
            .await
            .map_err(ApiError::from_store)?;
        mcpstore::agents::reload();
    }
    Ok(success(
        &format!("Plugin {id} disabled"),
        json!({ "id": id, "enabled": false }),
    ))
}

/// Serve the installed plugin's declared icon file from disk. Uninstalled
/// plugins and plugins without an icon error — the UI renders nothing rather
/// than guessing a brand asset.
pub(super) async fn plugin_icon<T: PanelCtx>(
    State(_state): State<Arc<T>>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let (path, _name) = mcpstore::agents::market::icon_path(&id).map_err(ApiError::from_store)?;
    let bytes = std::fs::read(&path).map_err(|error| {
        ApiError::from_store(mcpstore::Error::new(
            mcpstore::FailureCode::Internal,
            format!("plugin {id}: failed to read icon: {error}"),
        ))
    })?;
    let content_type = match path.extension().and_then(|ext| ext.to_str()) {
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    };
    let response = (
        axum::http::StatusCode::OK,
        [
            ("content-type", content_type),
            (
                "cache-control",
                "no-store", // icon follows the install; a stale cache could outlive an uninstall
            ),
        ],
        bytes,
    )
        .into_response();
    Ok(response)
}
