use std::{path::PathBuf, sync::Arc};

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
    Extension, Json,
};
use mcpstore::{client_config, Error, FailureCode};
use serde::Deserialize;
use serde_json::Value;

use super::{client::default_gateway_url, panel_auth::TrustedPanel, success, ApiError, PanelCtx};

#[derive(Deserialize)]
pub(super) struct WorkspaceQuery {
    pub(super) workspace: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Change {
    action: String,
    name: String,
    value: Option<Value>,
    revision: String,
    entry_id: Option<String>,
    /// Write section for a bare `add`: `user` (primary document) or
    /// `project_shared` (the selected workspace file). Absent → primary.
    #[serde(default)]
    scope: Option<String>,
}

// Agent documents can contain credentials and executable commands. Other
// panel routes permit CORS; don't expose this editor to foreign web origins.
pub(super) fn authorize(
    trusted: Option<Extension<TrustedPanel>>,
    headers: &HeaderMap,
) -> Result<(), ApiError> {
    let same_origin = match headers.get("sec-fetch-site") {
        Some(site) => site == "same-origin",
        None => match headers.get(header::ORIGIN) {
            None => true, // Non-browser caller; the panel guard still applies.
            Some(origin) => origin
                .to_str()
                .ok()
                .and_then(|s| s.parse::<axum::http::Uri>().ok())
                .is_some_and(|uri| {
                    matches!(uri.scheme_str(), Some("http" | "https"))
                        && uri.authority().is_some_and(|authority| {
                            headers.get(header::HOST).and_then(|v| v.to_str().ok())
                                == Some(authority.as_str())
                        })
                }),
        },
    };
    if trusted.is_some() && same_origin {
        Ok(())
    } else {
        Err(ApiError::from_store(Error::new(
            FailureCode::ConnectionScope,
            "Agent config management requires a same-origin loopback or authenticated panel",
        )))
    }
}

async fn document_response(
    work: impl FnOnce() -> mcpstore::Result<Value> + Send + 'static,
) -> Result<Response, ApiError> {
    let data = tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ApiError::internal("Agent configuration worker failed"))?
        .map_err(ApiError::from_store)?;
    let mut response = success("Agent configuration", data).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub(super) async fn read<T: PanelCtx>(
    State(state): State<Arc<T>>,
    Path(id): Path<String>,
    Query(query): Query<WorkspaceQuery>,
    trusted: Option<Extension<TrustedPanel>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    authorize(trusted, &headers)?;
    let url = default_gateway_url(state.as_ref(), &id)?;
    document_response(move || {
        client_config::read_document_in_workspace(&id, &url, query.workspace.as_deref())
    })
    .await
}

pub(super) async fn mutate<T: PanelCtx>(
    State(state): State<Arc<T>>,
    Path(id): Path<String>,
    Query(query): Query<WorkspaceQuery>,
    trusted: Option<Extension<TrustedPanel>>,
    headers: HeaderMap,
    Json(change): Json<Change>,
) -> Result<Response, ApiError> {
    authorize(trusted, &headers)?;
    let url = default_gateway_url(state.as_ref(), &id)?;
    document_response(move || {
        client_config::mutate_document_in_workspace(
            &id,
            &url,
            &change.action,
            &change.name,
            change.value,
            &change.revision,
            query.workspace.as_deref(),
            change.entry_id.as_deref(),
            change.scope.as_deref(),
        )
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_requires_trusted_panel_and_same_origin_browser() {
        let mut headers = HeaderMap::new();
        assert!(authorize(None, &headers).is_err());
        let trusted = || Some(Extension(TrustedPanel));
        headers.insert(header::HOST, HeaderValue::from_static("localhost:1828"));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://other.example"),
        );
        assert!(authorize(trusted(), &headers).is_err());
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://localhost:1828"),
        );
        assert!(authorize(trusted(), &headers).is_ok());
        headers.insert("sec-fetch-site", HeaderValue::from_static("same-site"));
        assert!(authorize(trusted(), &headers).is_err());
        headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(authorize(trusted(), &headers).is_ok());
    }
}
