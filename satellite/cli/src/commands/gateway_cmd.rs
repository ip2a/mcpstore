use std::sync::Arc;

use axum::body::{Body, HttpBody};
use axum::extract::{Query, State};
use axum::http::{header, HeaderName, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use clap::Args;
use futures_util::TryStreamExt;
use mcpstore::client_wire;
use mcpstore::{MCPStore, ScopeRef};

use crate::gateway::{
    normalize_http_path, report_gateway_boot, streamable_http_router, GatewayBoot,
    GatewayBootPhase, GatewayBootReporter, GatewayCallLog, GatewayCatalog, GatewayOptions,
    GatewayServer, FS_CATALOG_ROUTE,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tower::ServiceExt as _;

mod projection_watch;

use crate::BoxErr;

/// `mcpstore gateway`: a fault-isolated HTTP proxy. The daemon owns the MCP
/// store, mounts, catalogs and every upstream connection; this process only
/// applies the public guard chain and streams requests to the daemon.
#[derive(Args, Debug)]
pub struct GatewayArgs {
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    #[arg(long)]
    pub port: u16,
    #[arg(long, default_value = "/mcp")]
    pub path: String,
    #[arg(long)]
    pub upstream_url: String,
}

#[derive(Clone)]
struct ProxyState {
    client: reqwest::Client,
    upstream: reqwest::Url,
    token: Arc<String>,
}

pub async fn run(args: GatewayArgs) -> Result<(), BoxErr> {
    let token = std::env::var("MCPSTORE_GATEWAY_TOKEN")
        .map_err(|_| err("MCPSTORE_GATEWAY_TOKEN is required"))?;
    // Per-launch secret shared with the spawner: the readiness probe must
    // attribute the answer to THIS child — a port squatter answering 200 on
    // the same port must never commit a launch.
    let launch_token = std::env::var("MCPSTORE_GATEWAY_LAUNCH_TOKEN")
        .map_err(|_| err("MCPSTORE_GATEWAY_LAUNCH_TOKEN is required"))?;
    let upstream = reqwest::Url::parse(&args.upstream_url)?;
    if upstream.scheme() != "http"
        || !upstream.username().is_empty()
        || upstream.password().is_some()
        || upstream.path() != "/"
        || upstream.query().is_some()
        || upstream.fragment().is_some()
    {
        return Err(err("--upstream-url must be a bare http origin"));
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(5))
        .build()?;
    let addr = format!("{}:{}", args.host, args.port);
    report_gateway_boot(GatewayBoot::new(GatewayBootPhase::Binding));
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(error) => {
            report_gateway_boot(GatewayBoot::failed(format!(
                "Failed to bind gateway listener on {addr}: {error}"
            )));
            return Err(error.into());
        }
    };
    gateway_log(&format!("[GATEWAY] proxy listening on http://{addr} (upstream {upstream})"));
    let state = ProxyState {
        client,
        upstream,
        token: Arc::new(token),
    };
    let limiter = Arc::new(crate::gateway::guards::RateLimiter::new());
    let generic_path = args.path.clone();
    let launch_secret = Arc::new(launch_token);
    // Child-local launch attribution rides the /health answer itself: this
    // process serves /health by proxying the daemon backend and injecting
    // the per-launch secret. A dedicated probe route (the old
    // GET /gateway/launch) collided with configurable mount paths — a
    // generic mount at /gateway or /gateway/launch turned the probe into a
    // POST-only MCP face and the launch never became ready. A squatter
    // cannot forge the secret, and the daemon backend never sees it.
    let app = axum::Router::new()
        .route(
            "/health",
            axum::routing::get(move |State(state): State<ProxyState>| {
                let launch_token = Arc::clone(&launch_secret);
                async move { health_with_launch(state, launch_token).await }
            }),
        )
        .fallback(axum::routing::any(proxy_request))
        .with_state(state)
        .layer(axum::middleware::from_fn(move |request, next| {
            crate::gateway::guards::guard_chain(
                generic_path.clone(),
                Arc::clone(&limiter),
                request,
                next,
            )
        }));
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// The child's /health: proxy the daemon backend's gateway health answer and
/// inject this launch's secret into the JSON body. The parent's readiness
/// probe reads BOTH facts from this one response — reachability of the
/// authenticated backend and attribution to THIS child.
async fn health_with_launch(state: ProxyState, launch_token: Arc<String>) -> Response {
    let mut upstream = state.upstream.clone();
    upstream.set_path("/internal/gateway/health");
    let response = match state
        .client
        .get(upstream)
        .bearer_auth(state.token.as_str())
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("daemon gateway backend unavailable: {error}"),
            )
                .into_response();
        }
    };
    let status = response.status();
    let headers = response.headers().clone();
    let body = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("daemon gateway backend unreadable: {error}"),
            )
                .into_response();
        }
    };
    // A non-2xx or non-object body passes through untouched — only a real
    // health answer from the daemon backend carries the launch proof.
    let injected = if status.is_success() {
        serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&body)
            .ok()
            .and_then(|mut object| {
                object.insert(
                    "launch".to_string(),
                    serde_json::Value::String(launch_token.as_str().to_string()),
                );
                serde_json::to_vec(&object)
                    .ok()
                    .map(axum::body::Body::from)
            })
    } else {
        None
    };
    let mut response = Response::builder().status(status);
    for (name, value) in headers.iter() {
        // content-length is dropped: the injected body has a different size.
        if !is_hop_by_hop(name) && name != header::CONTENT_LENGTH {
            response = response.header(name, value);
        }
    }
    match injected {
        Some(body) => response.body(body).unwrap_or_else(|_| status.into_response()),
        None => response
            .body(axum::body::Body::from(body))
            .unwrap_or_else(|_| status.into_response()),
    }
}

async fn proxy_request(State(state): State<ProxyState>, request: Request<Body>) -> Response {    let (parts, body) = request.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let mut upstream = state.upstream.clone();
    let path = path_and_query.split('?').next().unwrap_or("/");
    upstream.set_path(&format!("/internal/gateway{path}"));
    upstream.set_query(parts.uri.query());
    let mut builder = state
        .client
        .request(parts.method, upstream)
        .bearer_auth(state.token.as_str());
    let connection_headers = connection_header_names(&parts.headers);
    for (name, value) in &parts.headers {
        if is_hop_by_hop(name)
            || connection_headers.contains(name)
            || matches!(name.as_str(), "host" | "authorization" | "cookie")
        {
            continue;
        }
        builder = builder.header(name, value);
    }
    if body.size_hint().exact() != Some(0) {
        builder = builder.body(reqwest::Body::wrap_stream(body.into_data_stream().map_err(
            |error| std::io::Error::new(std::io::ErrorKind::Other, error.to_string()),
        )));
    }
    match builder.send().await {
        Ok(response) => proxy_response(response),
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            format!("daemon gateway backend unavailable: {error}"),
        )
            .into_response(),
    }
}

fn proxy_response(response: reqwest::Response) -> Response {
    let status = response.status();
    let headers = response.headers().clone();
    let body = Body::from_stream(
        response
            .bytes_stream()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error.to_string())),
    );
    let mut converted = Response::new(body);
    *converted.status_mut() = status;
    let connection_headers = connection_header_names(&headers);
    for (name, value) in &headers {
        if !is_hop_by_hop(name) && !connection_headers.contains(name) {
            converted.headers_mut().append(name, value.clone());
        }
    }
    converted
}

fn connection_header_names(
    headers: &axum::http::HeaderMap,
) -> std::collections::HashSet<HeaderName> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect()
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "content-length"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn err(message: &str) -> BoxErr {
    Box::new(std::io::Error::new(std::io::ErrorKind::Other, message))
}

fn wired_ledger_path(store: &MCPStore) -> std::path::PathBuf {
    let app_config_path = store.config_manager().app_config_path();
    app_config_path
        .parent()
        .map(|dir| dir.join("gateway-wired.json"))
        .unwrap_or_else(|| std::path::PathBuf::from("gateway-wired.json"))
}

/// Daemon-owned MCP backend. Its lifetime is independent of proxy children,
/// so stopping or restarting a gateway never rebuilds mounts or connections.
/// Hot-added scope mounts live only in this backend's memory: they survive a
/// proxy restart on identical launch options, but a daemon restart or changed
/// options rebuilds from the wired ledger plus the launch options — the
/// caller must re-ensure any other scope it still needs.
pub(crate) struct GatewayRuntime {
    options: GatewayOptions,
    router: axum::Router,
    mounts: Arc<MountReconciler>,
    reconcile: tokio::task::JoinHandle<()>,
    projection_watch: tokio::task::JoinHandle<()>,
}

impl GatewayRuntime {
    pub(crate) async fn build(
        store: Arc<MCPStore>,
        options: GatewayOptions,
        report: Option<GatewayBootReporter>,
    ) -> Result<Arc<Self>, BoxErr> {
        let app_config = store.config_manager().load_app_config_or_default()?;
        let call_log = GatewayCallLog::open(
            &crate::telemetry::db_path(store.config_manager()),
            &app_config.diagnostics.gateway_calls,
        )?;
        let wired_path = wired_ledger_path(&store);
        if let Some(report) = &report {
            report(GatewayBoot::new(GatewayBootPhase::Mounting));
        }
        // Subscribe before the first snapshot, including every mount built below.
        let membership = store.subscribe_scope_membership_changes();
        let feed = store.subscribe_tool_projection_changes().await?;
        let mount_set = build_mounts(&store, &options, Arc::clone(&call_log), &wired_path).await?;
        let generic_path = normalize_http_path(&options.path);
        // Claim only the launch scopes this build actually mounted as
        // caller-less scope mounts. A launch scope whose path is already
        // served by a wired client mount is governed by the ledger —
        // claiming it here would exempt the wired mount from pruning and
        // keep serving it after the client deactivates.
        let ensured_scopes = scope_claims(&mount_set.routers, &options.agent_scopes);
        let mounts = Arc::new(std::sync::RwLock::new(mount_set.routers));
        let projections = Arc::new(std::sync::RwLock::new(Vec::new()));
        publish_projections(&mounts, &projections);
        let calls = axum::Router::new()
            .route("/calls", axum::routing::get(calls_route))
            .with_state(call_log.clone());
        let projection = axum::Router::new()
            .route("/projection", axum::routing::get(projection_route))
            .with_state(Arc::clone(&projections));
        let health = axum::Router::new()
            .route("/health", axum::routing::get(health_route))
            .with_state(HealthState {
                mounts: Arc::clone(&mounts),
                projections: Arc::clone(&projections),
            });
        // Exact mount dispatch: an inactive client URL must never fall back to `/mcp`.
        let router = axum::Router::new()
            .merge(calls)
            .merge(projection)
            .merge(health)
            .fallback(axum::routing::any(mount_dispatch).with_state(Arc::clone(&mounts)));
        let mounts = Arc::new(MountReconciler {
            store,
            options: options.clone(),
            call_log,
            wired_path,
            mounts,
            projections,
            generic_path,
            ensured_scopes: std::sync::RwLock::new(ensured_scopes),
            update: tokio::sync::Mutex::new(()),
        });
        let projection_watch = tokio::spawn(projection_watch::run(Arc::clone(&mounts), feed, membership));
        let reconcile = tokio::spawn(reconcile_loop(Arc::clone(&mounts)));
        Ok(Arc::new(Self {
            options,
            router,
            mounts,
            reconcile,
            projection_watch,
        }))
    }

    pub(crate) fn matches(&self, options: &GatewayOptions) -> bool {
        &self.options == options
    }

    /// Does this runtime already serve `scope`'s public surface? Agent scopes
    /// answer from the live mount table: launch-time coverage goes stale the
    /// moment a same-named client's mount is reclaimed, and a stale "yes"
    /// would skip the very ensure that should rebuild the path. The generic
    /// mount's scope is fixed for the launch's lifetime, so the launch options
    /// stay authoritative for it.
    pub(crate) fn covers(&self, scope: &ScopeRef) -> bool {
        let ScopeRef::Agent { agent_id } = scope else {
            return self.options.covers(scope);
        };
        self.mounts
            .mounts
            .read()
            .map(|mounts| mounts.contains_key(&agent_mount_path(agent_id)))
            .unwrap_or(false)
    }

    /// The generic mount's scope (fixed for the launch's lifetime).
    pub(crate) fn generic_scope(&self) -> &ScopeRef {
        &self.options.scope
    }

    /// Hot-add `scope` as a dedicated mount on the running runtime: the proxy
    /// child and every existing mount keep serving untouched; the new path is
    /// routable as soon as this returns. Errors leave the runtime unchanged.
    pub(crate) async fn ensure_scope(
        self: &Arc<Self>,
        scope: &ScopeRef,
    ) -> Result<(), BoxErr> {
        let ScopeRef::Agent { agent_id } = scope else {
            return Err(err(
                "the generic mount's scope is fixed for the launch; restart the gateway",
            ));
        };
        let path = agent_mount_path(agent_id);
        {
            let mounts = self
                .mounts
                .mounts
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if mounts.contains_key(&path) {
                return Ok(());
            }
        }
        let _update = self.mounts.update.lock().await;
        // Re-check under the update lock: another ensure may have won.
        {
            let mounts = self
                .mounts
                .mounts
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if mounts.contains_key(&path) {
                return Ok(());
            }
        }
        let mount = build_scope_mount(
            &self.mounts.store,
            &self.options,
            &self.mounts.call_log,
            agent_id,
        )
        .await?;
        // Drop the write guard before rebuilding projections: the rebuild
        // reads this same registry, and a guard held across it wedges the
        // whole face (mount dispatch and /health read it per request). The
        // registry recovers a poisoned lock via `PoisonError::into_inner`:
        // the map is structurally intact, and every registry user shares
        // that semantics — no user treats a poison as "no mounts".
        let mut map = self
            .mounts
            .mounts
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(path.clone(), mount);
        drop(map);
        gateway_log(&format!("[GATEWAY] mounted {path} (hot)"));
        publish_projections(&self.mounts.mounts, &self.mounts.projections);
        // Record the scope as runtime-owned while still holding the update
        // lock, so the next reconciliation tick cannot prune the fresh mount.
        self.mounts
            .ensured_scopes
            .write()
            .map_err(|_| err("gateway scope registry unavailable; cannot keep the mount"))?
            .insert(path.clone());
        Ok(())
    }

    /// Undo a scope mount this runtime added for a launch whose later agent
    /// failed: a failed batch ensure must leave no runtime-owned path behind,
    /// or the same client's later activation keeps reconciling against the
    /// failed launch's exposure ("Failed to reconcile gateway mount …").
    /// Best-effort by design — the launch has already failed; every step
    /// here only shrinks the residue.
    pub(crate) async fn unwind_scope(self: &Arc<Self>, agent_id: &str) {
        let path = agent_mount_path(agent_id);
        let _update = self.mounts.update.lock().await;
        let mut map = self
            .mounts
            .mounts
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Ownership check under the update lock: a concurrent reconcile
        // may have replaced this launch's caller-less mount with a wired
        // client's between insertion and unwind — that mount belongs to
        // the ledger now and must keep serving. Only a still caller-less
        // mount is this launch's own addition.
        let owned_by_client = map
            .get(&path)
            .is_some_and(|mount| mount.projection.caller.is_some());
        if owned_by_client {
            drop(map);
            gateway_log(&format!(
                "[GATEWAY] {path} was taken over by a client mount; launch unwind leaves it serving"
            ));
            return;
        } else if map.remove(&path).is_none() {
            // Nothing this launch added survived — nothing to unwind.
            return;
        }
        drop(map);
        release_scope_claim(&self.mounts.ensured_scopes, &path);
        publish_projections(&self.mounts.mounts, &self.mounts.projections);
        gateway_log(&format!("[GATEWAY] unmounted {path} (launch unwind)"));
    }

    /// Build the mount a lifecycle change will commit, from the ledger entry
    /// it will be persisted with. This is the cancellable part of the change:
    /// callers run it BEFORE any persistence, so a dropped request leaves the
    /// ledger, the binding registry and the mount table untouched.
    pub(crate) async fn build_client_mount(
        &self,
        entry: &client_wire::WiredEntry,
    ) -> mcpstore::Result<(String, LiveMount)> {
        build_mount(
            &self.mounts.store,
            &self.mounts.options,
            &self.mounts.call_log,
            entry,
        )
        .await
        .map_err(|error| {
            mcpstore::Error::new(
                mcpstore::FailureCode::Internal,
                format!("gateway mount build failed: {error}"),
            )
        })
    }

    /// Commit a mount-table change in one protected section: the update lock
    /// keeps the periodic reconcile out, and the closure is synchronous, so a
    /// dropped request can never cancel a half-applied commit — cancellation
    /// can only land on the awaits BEFORE this call (lock wait, mount build).
    pub(crate) async fn commit_mounts(
        &self,
        commit: impl FnOnce(&MountReconciler) -> mcpstore::Result<()>,
    ) -> mcpstore::Result<()> {
        let _update = self.mounts.update.lock().await;
        commit(&self.mounts)
    }

    pub(crate) async fn handle(&self, request: Request<Body>) -> Response {
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("gateway backend router is infallible")
    }
}

impl Drop for GatewayRuntime {
    fn drop(&mut self) {
        self.reconcile.abort();
        self.projection_watch.abort();
    }
}

#[cfg(test)]
impl GatewayRuntime {
    /// Test barrier: hold the reconcile's update lock until the test releases
    /// it, so lifecycle commits and unwinds queue behind a deterministic park.
    /// Purely asynchronous — a blocking wait would starve a runtime worker.
    pub(crate) async fn park_reconcile(&self, release: tokio::sync::oneshot::Receiver<()>) {
        let _update = self.mounts.update.lock().await;
        let _ = release.await;
    }
}

/// What a mount must match to stay as it is: the ledger's derived scope and
/// exposure. A diverging fingerprint rebuilds the mount.
#[derive(Clone, PartialEq)]
struct MountFingerprint {
    scope: ScopeRef,
    expose: mcpstore::client_wire::ExposeConfig,
}

/// One wired mount as currently served: its dispatch router plus the
/// fingerprint, projection handle, and catalog handle reconciliation needs.
pub(crate) struct LiveMount {
    fingerprint: MountFingerprint,
    router: axum::Router,
    projection: MountProjection,
    catalog: Arc<GatewayCatalog>,
}

#[derive(Default)]
struct MountSet {
    routers: std::collections::HashMap<String, LiveMount>,
}

async fn build_mount(
    store: &Arc<MCPStore>,
    options: &GatewayOptions,
    shared_log: &Arc<GatewayCallLog>,
    entry: &client_wire::WiredEntry,
) -> Result<(String, LiveMount), BoxErr> {
    let scope = entry.scope();
    let expose = entry.effective_expose();
    let wired_options = GatewayOptions {
        scope: scope.clone(),
        // A caller mount must not inherit a generic gateway's explicit target.
        instance_id: None,
        session_key: None,
        expose_session_state_tools: expose.session_state,
        expose_tool_route_tools: expose.tool,
        expose_prompt_route_tools: expose.prompt,
        expose_resource_route_tools: expose.resource,
        expose_openapi_tools: expose.openapi,
        expose_service_tools: expose.service,
        expose_kv_tools: expose.kv,
        expose_search_tools: expose.search,
        ..options.clone()
    };
    let path = format!("/mcp/{}", entry.client_id);
    let caller = Some(entry.client_id.clone());
    let server = build_server(
        Arc::clone(store),
        wired_options,
        caller.clone(),
        Arc::clone(shared_log),
    )
    .await?;
    let projection = MountProjection {
        caller,
        issues: server.projection_handle(),
    };
    let catalog = server.catalog_handle();
    let router = streamable_http_router(server, &path);
    Ok((
        path,
        LiveMount {
            fingerprint: MountFingerprint { scope, expose },
            router,
            projection,
            catalog,
        },
    ))
}

/// Initial mount construction: fail loud on an unreadable ledger (there is no
/// previous runtime to preserve), skip-with-warning on
/// a mount that individually fails to build so one bad client doesn't take
/// down the rest of the gateway (projection resilience, M2).
///
/// The generic `/mcp` path and client mounts are separate exact routes.
async fn build_mounts(
    store: &Arc<MCPStore>,
    options: &GatewayOptions,
    shared_log: Arc<GatewayCallLog>,
    wired_path: &std::path::Path,
) -> Result<MountSet, BoxErr> {
    let mut set = MountSet::default();
    let wired_state = client_wire::load_wired_state(wired_path)?;
    for entry in &wired_state.entries {
        match build_mount(store, options, &shared_log, entry).await {
            Ok((path, mount)) => {
                set.routers.insert(path, mount);
            }
            Err(error) => {
                gateway_log(&format!("[GATEWAY] skipping mount for {}: {error}", entry.client_id));
            }
        }
    }

    // Generic mount from the CLI options; its exposure is fixed for the
    // process lifetime, so reconciliation never removes it.
    let generic_path = normalize_http_path(&options.path);
    let generic_server =
        build_server(Arc::clone(store), options.clone(), None, Arc::clone(&shared_log)).await?;
    let generic_projection = MountProjection {
        caller: None,
        issues: generic_server.projection_handle(),
    };
    let generic_catalog = generic_server.catalog_handle();
    let generic_router = streamable_http_router(generic_server, &generic_path);
    set.routers.insert(
        generic_path,
        LiveMount {
            fingerprint: MountFingerprint {
                scope: options.scope.clone(),
                expose: mcpstore::client_wire::ExposeConfig {
                    session_state: options.expose_session_state_tools,
                    tool: options.expose_tool_route_tools,
                    prompt: options.expose_prompt_route_tools,
                    resource: options.expose_resource_route_tools,
                    openapi: options.expose_openapi_tools,
                    service: options.expose_service_tools,
                    kv: options.expose_kv_tools,
                    search: options.expose_search_tools,
                },
            },
            router: generic_router,
            projection: generic_projection,
            catalog: generic_catalog,
        },
    );

    // Dedicated mounts for the launch's extra agent scopes. Their paths
    // (`/mcp/<agent_id>`) share the generic mount's reserved client space, so
    // a wired client carrying the same id would collide; ensure rebuilt mounts
    // win over a stale wired one, and initial builds skip the collision.
    for agent_id in &options.agent_scopes {
        let path = agent_mount_path(agent_id);
        if set.routers.contains_key(&path) {
            gateway_log(&format!("[GATEWAY] skipping scope mount {path}: the path is already served"));
            continue;
        }
        match build_scope_mount(store, options, &shared_log, agent_id).await {
            Ok(mount) => {
                gateway_log(&format!("[GATEWAY] mounted {path}"));
                set.routers.insert(path, mount);
            }
            Err(error) => {
                gateway_log(&format!("[GATEWAY] skipping scope mount for agent {agent_id}: {error}"));
            }
        }
    }

    Ok(set)
}

/// Mount path of a launch's dedicated agent-scope surface.
fn agent_mount_path(agent_id: &str) -> String {
    format!("{}/{}", normalize_http_path("/mcp"), agent_id)
}

/// Runtime-owned scope claims from a freshly built mount set: the mount path
/// of every launch scope that was built as a caller-less scope mount. A
/// launch scope whose path is occupied by a wired client mount (caller set)
/// stays unclaimed — the ledger governs it — and so does one whose mount
/// build was skipped: nothing exists to own.
fn scope_claims(
    mounted: &std::collections::HashMap<String, LiveMount>,
    agent_scopes: &[String],
) -> std::collections::BTreeSet<String> {
    agent_scopes
        .iter()
        .map(|agent_id| agent_mount_path(agent_id))
        .filter(|path| {
            mounted
                .get(path)
                .is_some_and(|mount| mount.projection.caller.is_none())
        })
        .collect()
}

/// Build the dedicated mount of one agent scope: caller-less, so its FS
/// catalog binding carries no client id and `mcpstore fs publish` for that
/// agent can assert against it.
async fn build_scope_mount(
    store: &Arc<MCPStore>,
    options: &GatewayOptions,
    shared_log: &Arc<GatewayCallLog>,
    agent_id: &str,
) -> Result<LiveMount, BoxErr> {
    let scope_options = GatewayOptions {
        scope: ScopeRef::Agent {
            agent_id: agent_id.to_string(),
        },
        instance_id: None,
        session_key: None,
        ..options.clone()
    };
    let path = agent_mount_path(agent_id);
    let server = build_server(Arc::clone(store), scope_options, None, Arc::clone(shared_log)).await?;
    let projection = MountProjection {
        caller: None,
        issues: server.projection_handle(),
    };
    let catalog = server.catalog_handle();
    let router = streamable_http_router(server, &path);
    Ok(LiveMount {
        fingerprint: MountFingerprint {
            scope: ScopeRef::Agent {
                agent_id: agent_id.to_string(),
            },
            expose: mcpstore::client_wire::ExposeConfig::default(),
        },
        router,
        projection,
        catalog,
    })
}

/// Rebuild the shared projection list from every live mount (wired + generic).
/// Callers must not hold a mounts lock guard: the rebuild reads the registry.
/// A failed read or write is an error, never an empty view — publishing an
/// empty list would unlist every tool the mounts still serve.
/// Gateway lifecycle logging. The CLI's stderr can be a closed pipe (a host
/// detached, a log reader died), and `eprintln!` panics on that write
/// error — a panic inside a commit or unwind section poisons the mount
/// table and kills the task that still owes a settlement. Log writes
/// therefore never panic, and call sites keep them outside the table's
/// locks so a slow stderr cannot hold the registry.
pub(crate) fn gateway_log(message: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{message}");
}

/// Republish the projections from the live mount registry. Both registries
/// recover from a poisoned lock via `PoisonError::into_inner`: the guarded
/// data is structurally intact, so the last-known view stays readable and
/// the recovery write is a wholesale replace — readers never fall back to an
/// empty table and publication cannot silently fail.
fn publish_projections(
    mounts: &Arc<std::sync::RwLock<std::collections::HashMap<String, LiveMount>>>,
    projections: &Arc<std::sync::RwLock<ProjectionMounts>>,
) {
    let all = mounts
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .map(|mount| mount.projection.clone())
        .collect::<Vec<_>>();
    let mut guard = projections
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = all;
}

/// One gateway mount's live projection report, for the /projection route the
/// daemon's /gateway/projection forwards to.
#[derive(Clone)]
struct MountProjection {
    caller: Option<String>,
    issues: std::sync::Arc<std::sync::Mutex<Vec<crate::gateway::ProjectionIssue>>>,
}

type ProjectionMounts = Vec<MountProjection>;

async fn projection_route(
    State(projections): State<Arc<std::sync::RwLock<ProjectionMounts>>>,
) -> Response {
    // A poisoned registry still holds the last valid view: recover the
    // guard rather than reporting an empty mount table.
    let mounts: Vec<Value> = projections
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|mount| {
            let issues = mount
                .issues
                .lock()
                .map(|guard| guard.iter().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
            json!({ "caller": mount.caller, "issues": issues })
        })
        .collect();
    axum::Json(json!({
        "success": true,
        "data": { "running": true, "mounts": mounts },
    }))
    .into_response()
}

/// What the gateway health route reads: the live mount registry and the
/// projection list (served-mount count).
#[derive(Clone)]
struct HealthState {
    mounts: Arc<std::sync::RwLock<std::collections::HashMap<String, LiveMount>>>,
    projections: Arc<std::sync::RwLock<ProjectionMounts>>,
}

/// Gateway liveness plus the two counters the R4 stress trajectory correlates
/// against shell-side RSS: how many mounts are served and how many catalog
/// rebuilds have completed since mount builds.
async fn health_route(State(health): State<HealthState>) -> Response {
    // Poisoned registries still hold their last valid view: recover rather
    // than reporting zeros.
    let mount_count = health
        .projections
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len();
    let rebuilds: u64 = health
        .mounts
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .map(|mount| mount.catalog.rebuild_count())
        .sum();
    axum::Json(json!({
        "success": true,
        "data": { "running": true, "mounts": mount_count, "catalog_rebuilds": rebuilds },
    }))
    .into_response()
}

/// Only registered endpoints are routable, not children of the generic mount.
/// The one child served is a mount's own FS catalog route.
fn select_mount<'a>(
    path: &str,
    mounts: &'a std::collections::HashMap<String, LiveMount>,
) -> Option<&'a LiveMount> {
    let path = path.trim_end_matches('/');
    mounts.get(path).or_else(|| {
        let mount = path.strip_suffix(FS_CATALOG_ROUTE)?.strip_suffix('/')?;
        mounts.get(mount)
    })
}

/// Dispatch a request onto its mount's router (wired `/mcp/<id>` or generic
/// `/mcp`). The registry changes under the reconciliation loop, so the map is
/// read per request. A poisoned lock recovers its intact map: the same
/// semantics every registry user shares — dispatch never serves a phantom
/// 404 because a log write panicked elsewhere.
async fn mount_dispatch(
    State(mounts): State<Arc<std::sync::RwLock<std::collections::HashMap<String, LiveMount>>>>,
    request: axum::extract::Request,
) -> Response {
    let path = request.uri().path();
    let router = select_mount(
        path,
        &mounts.read().unwrap_or_else(std::sync::PoisonError::into_inner),
    )
    .map(|mount| mount.router.clone());
    match router {
        Some(router) => router
            .oneshot(request)
            .await
            .expect("router service is infallible"),
        None => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

/// Outcome of reading the wired ledger on a reconciliation tick. Missing is
/// distinct from empty: with live mounts running, a vanished ledger is an
/// unreadable state (missing ≠ empty) and must not unmount anything.
enum LedgerRead {
    State(client_wire::WiredState),
    Missing,
    Unreadable(String),
}

fn read_wired_ledger(path: &std::path::Path) -> LedgerRead {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_or_else(
            |error| LedgerRead::Unreadable(error.to_string()),
            LedgerRead::State,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => LedgerRead::Missing,
        Err(error) => LedgerRead::Unreadable(error.to_string()),
    }
}

const RECONCILE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Re-read the wired ledger and apply the diff to the live mounts. Projection
/// invalidation already rides the daemon's local event bus; no cross-process
/// scopes replay is needed.
/// Fail-safe prune: a ledger that can't be read (parse failure or vanished
/// file) means nothing is killed; the warning repeats only when the ledger
/// state changes, not every 5s.
pub(crate) struct MountReconciler {
    store: Arc<MCPStore>,
    options: GatewayOptions,
    call_log: Arc<GatewayCallLog>,
    wired_path: std::path::PathBuf,
    mounts: Arc<std::sync::RwLock<std::collections::HashMap<String, LiveMount>>>,
    projections: Arc<std::sync::RwLock<ProjectionMounts>>,
    generic_path: String,
    /// Agent-scope mounts this runtime owns by contract (launch scopes plus
    /// hot-added ones). Not ledger-backed, so the ledger diff must never
    /// prune them.
    ensured_scopes: std::sync::RwLock<std::collections::BTreeSet<String>>,
    update: tokio::sync::Mutex<()>,
}

impl MountReconciler {
    async fn apply(&self, state: &client_wire::WiredState) -> Result<(), BoxErr> {
        // Snapshot the runtime-owned paths before awaiting: the guard never
        // spans the reconciliation work. An unreadable claim registry must
        // skip the whole round — pruning with only the generic path in hand
        // would unmount every runtime-owned scope.
        let keep = self.retain_paths()?;
        reconcile_once(
            &self.store,
            &self.options,
            &self.call_log,
            state,
            &self.mounts,
            &self.projections,
            &keep,
            &self.ensured_scopes,
        )
        .await;
        Ok(())
    }

    /// Install a committed mount. On success the mount's ownership moved to
    /// the ledger, so any runtime claim on the path is released — the same
    /// handover the reconcile rebuild performs; keeping the stale claim
    /// would exempt the path from pruning after the ledger says otherwise.
    /// The registry recovers a poisoned lock (its map is structurally
    /// intact and every user shares the recovery semantics), so this cannot
    /// fail — a commit that reached here is always visible to dispatch.
    pub(crate) fn insert_mount(&self, path: String, mount: LiveMount) {
        {
            let mut map = self
                .mounts
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.insert(path.clone(), mount);
        }
        release_scope_claim(&self.ensured_scopes, &path);
        gateway_log(&format!("[GATEWAY] mounted {path} (lifecycle commit)"));
    }

    /// Remove a committed mount; the reconcile tick prunes whatever the
    /// ledger no longer lists.
    pub(crate) fn remove_mount(&self, path: &str) {
        let removed = {
            let mut map = self
                .mounts
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.remove(path).is_some()
        };
        if removed {
            gateway_log(&format!("[GATEWAY] unmounted {path} (lifecycle commit)"));
        }
    }

    /// An activation may take a path over only through a real rebuild: a
    /// caller-less mount already serving the identical surface stays
    /// runtime-owned — the ledger record would add nothing it doesn't
    /// already serve, and silently transferring ownership would let a
    /// later unwire prune a mount the runtime itself added. Refusing here
    /// persists nothing: the caller hasn't written the ledger yet.
    pub(crate) fn refuse_same_surface_takeover(
        &self,
        path: &str,
        mount: &LiveMount,
    ) -> mcpstore::Result<()> {
        let taken = self
            .mounts
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(path)
            .is_some_and(|live| {
                live.projection.caller.is_none() && live.fingerprint == mount.fingerprint
            });
        if taken {
            return Err(mcpstore::Error::new(
                mcpstore::FailureCode::Internal,
                format!("Failed to reconcile gateway mount {path}"),
            ));
        }
        Ok(())
    }

    /// Remove a lifecycle change's mount only when it is this client's
    /// wired mount: a caller-less mount on the path is runtime-owned (a
    /// hot-added scope an identical or failed rebuild never replaced) and
    /// keeps serving — the ledger removal must not prune a mount it never
    /// owned.
    pub(crate) fn remove_client_mount(&self, path: &str, client_id: &str) {
        let wired_to_client = self
            .mounts
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(path)
            .is_some_and(|live| live.projection.caller.as_deref() == Some(client_id));
        if wired_to_client {
            self.remove_mount(path);
        } else {
            gateway_log(&format!(
                "[GATEWAY] {path} stays caller-less; the ledger removal leaves it serving"
            ));
        }
    }

    /// Republish the projections. Publication recovers a poisoned registry
    /// instead of failing over it: the last-known view stays readable and the
    /// recovery write is a wholesale replace, so readers never serve an
    /// empty table.
    pub(crate) fn publish(&self) {
        publish_projections(&self.mounts, &self.projections);
    }

    /// Paths reconciliation must never prune: the generic mount plus every
    /// runtime-owned agent scope.
    fn retain_paths(&self) -> Result<std::collections::HashSet<String>, BoxErr> {
        let scopes = self
            .ensured_scopes
            .read()
            .map_err(|_| err("gateway scope claim registry unavailable; reconciliation skipped"))?;
        let mut keep = std::collections::HashSet::from([self.generic_path.clone()]);
        keep.extend(scopes.iter().cloned());
        Ok(keep)
    }
}

/// Drop a path from the runtime-owned scope claims. A failed release is
/// loud: a claim that survives its ownership transfer would exempt the
/// ledger-governed mount from pruning forever.
fn release_scope_claim(
    ensured_scopes: &std::sync::RwLock<std::collections::BTreeSet<String>>,
    path: &str,
) {
    match ensured_scopes.write() {
        Ok(mut claims) => {
            claims.remove(path);
        }
        Err(_) => gateway_log(&format!(
            "[GATEWAY] scope claim registry unavailable; {path} keeps its runtime claim"
        )),
    }
}

async fn reconcile_loop(mounts: Arc<MountReconciler>) {
    let mut ticker = tokio::time::interval(RECONCILE_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // the first tick fires immediately; the mounts were just built
    ticker.tick().await;
    let mut quiet = false;
    loop {
        ticker.tick().await;
        let _update = mounts.update.lock().await;
        match read_wired_ledger(&mounts.wired_path) {
            LedgerRead::State(state) => {
                match mounts.apply(&state).await {
                    Ok(()) => quiet = false,
                    Err(error) => {
                        if !quiet {
                            gateway_log(&format!("[GATEWAY] reconciliation skipped: {error}"));
                        }
                        quiet = true;
                    }
                }
            }
            unreadable => {
                let reason = match unreadable {
                    LedgerRead::Unreadable(error) => format!("unreadable: {error}"),
                    _ => "missing while mounts are live".to_string(),
                };
                if !quiet {
                    gateway_log(&format!("[GATEWAY] wired ledger {reason}; keeping all mounts unchanged"));
                }
                quiet = true;
            }
        }
    }
}

async fn reconcile_once(
    store: &Arc<MCPStore>,
    options: &GatewayOptions,
    call_log: &Arc<GatewayCallLog>,
    state: &client_wire::WiredState,
    mounts: &Arc<std::sync::RwLock<std::collections::HashMap<String, LiveMount>>>,
    projections: &Arc<std::sync::RwLock<ProjectionMounts>>,
    keep: &std::collections::HashSet<String>,
    ensured_scopes: &std::sync::RwLock<std::collections::BTreeSet<String>>,
) {
    let (adds, rebuilds, removes) = plan_mount_changes(mounts, state, keep);
    let mut changed = !removes.is_empty();
    if !removes.is_empty() {
        // One write acquisition for the whole prune batch; the log lines run
        // after the guard drops.
        {
            let mut map = mounts.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            // Stateless mounts spawn nothing of their own — the store owns
            // the upstream instances — so dropping the entry leaves no
            // orphan process behind.
            for path in &removes {
                map.remove(path);
            }
        }
        for path in &removes {
            gateway_log(&format!("[GATEWAY] unmounted {path}"));
        }
    }
    for entry in adds {
        match build_mount(store, options, call_log, &entry).await {
            Ok((path, mount)) => {
                mounts
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(path.clone(), mount);
                gateway_log(&format!("[GATEWAY] mounted {path}"));
                changed = true;
            }
            Err(error) => {
                gateway_log(&format!(
                    "[GATEWAY] skipping new mount for {}: {error}",
                    entry.client_id
                ));
            }
        }
    }
    for entry in rebuilds {
        // A rebuild installs the ledger's mount on this path. Ownership
        // transfers only once the ledger's mount is actually serving: the
        // claim is released inside the successful-insert branch. Releasing
        // before the async build would let a failed build lose the path —
        // the old mount keeps serving, but the next unwire would revoke the
        // ledger entry and the next reconciliation would prune a route whose
        // wired replacement never existed.
        match build_mount(store, options, call_log, &entry).await {
            Ok((path, mount)) => {
                {
                    let mut map =
                        mounts.write().unwrap_or_else(std::sync::PoisonError::into_inner);
                    map.insert(path.clone(), mount);
                    release_scope_claim(ensured_scopes, &path);
                }
                gateway_log(&format!("[GATEWAY] rebuilt mount {path}"));
                changed = true;
            }
            Err(error) => {
                // fail-safe per mount: a mount that fails to rebuild keeps
                // serving its previous router — and keeps its runtime claim,
                // so the failed handover cannot lose the path to a later prune
                gateway_log(&format!(
                    "[GATEWAY] keeping existing mount for {}: {error}",
                    entry.client_id
                ));
            }
        }
    }
    if changed {
        publish_projections(mounts, projections);
    }
}

/// Diff the persisted activation records against the live mounts: what the
/// ledger adds, what diverged enough to rebuild, and what it no longer lists.
type MountPlan = (
    Vec<client_wire::WiredEntry>,
    Vec<client_wire::WiredEntry>,
    Vec<String>,
);

fn plan_mount_changes(
    mounts: &Arc<std::sync::RwLock<std::collections::HashMap<String, LiveMount>>>,
    state: &client_wire::WiredState,
    keep: &std::collections::HashSet<String>,
) -> MountPlan {
    let mut adds = Vec::new();
    let mut rebuilds = Vec::new();
    let mut removes = Vec::new();
    // The registry recovers a poisoned lock (its map is structurally
    // intact and every user shares the recovery semantics), so the diff
    // never skips on a poison.
    let running = mounts.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut ledger_paths = std::collections::HashSet::with_capacity(state.entries.len());
    for entry in &state.entries {
        let path = format!("/mcp/{}", entry.client_id);
        match running.get(&path) {
            None => adds.push(entry.clone()),
            Some(mount)
                if mount.fingerprint.scope != entry.scope()
                    || mount.fingerprint.expose != entry.effective_expose() =>
            {
                rebuilds.push(entry.clone());
            }
            _ => {}
        }
        ledger_paths.insert(path);
    }
    for path in running.keys() {
        // Runtime-owned mounts (the generic mount and ensured agent scopes)
        // are not ledger-backed; never prune them.
        if keep.contains(path) {
            continue;
        }
        if !ledger_paths.contains(path) {
            removes.push(path.clone());
        }
    }
    (adds, rebuilds, removes)
}

async fn build_server(
    store: Arc<MCPStore>,
    options: GatewayOptions,
    caller: Option<String>,
    call_log: Arc<GatewayCallLog>,
) -> Result<GatewayServer, BoxErr> {
    GatewayServer::from_store(store, &options, caller, call_log)
        .await
        .map_err(|error| err(&format!("failed to build gateway server: {error}")))
}

#[derive(Deserialize)]
struct CallsQuery {
    after: Option<u64>,
    wait_ms: Option<u64>,
}

/// GET /calls — the gateway's routed-call stream (the daemon's /gateway/requests
/// forwards here; same `after` + `wait_ms` long-poll semantics).
async fn calls_route(
    State(call_log): State<Arc<GatewayCallLog>>,
    Query(query): Query<CallsQuery>,
) -> Response {
    let after = query.after.unwrap_or(0);
    if let Some(wait_ms) = query.wait_ms.filter(|wait_ms| *wait_ms > 0) {
        let mut rx = call_log.subscribe();
        if call_log.latest_seq() <= after {
            let wait = std::time::Duration::from_millis(wait_ms.min(25_000));
            let _ = tokio::time::timeout(wait, rx.changed()).await;
        }
    }
    let (latest_seq, records) = call_log.snapshot_page(after);
    let requests: Vec<Value> = records
        .iter()
        .map(|record| serde_json::to_value(record).unwrap_or(Value::Null))
        .collect();
    axum::Json(json!({
        "success": true,
        "data": {
            "running": true,
            "requests": requests,
            "latest_seq": latest_seq,
        },
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcpstore::client_wire::{ExposeConfig, WiredState};

    #[tokio::test]
    async fn unavailable_daemon_is_a_loud_bad_gateway() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let state = ProxyState {
            client: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_millis(100))
                .build()
                .unwrap(),
            upstream: reqwest::Url::parse(&upstream).unwrap(),
            token: Arc::new("test-token".to_string()),
        };
        let response = proxy_request(
            State(state),
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }

    fn entry(client_id: &str, expose_tool: bool) -> client_wire::WiredEntry {
        client_wire::WiredEntry {
            client_id: client_id.into(),
            applied_at_unix_ms: 0,
            expose: Some(ExposeConfig {
                tool: expose_tool,
                ..Default::default()
            }),
        }
    }

    fn wired_mount(
        store: &std::sync::Arc<mcpstore::MCPStore>,
        entry: &client_wire::WiredEntry,
    ) -> (String, LiveMount) {
        (
            format!("/mcp/{}", entry.client_id),
            LiveMount {
                fingerprint: MountFingerprint {
                    scope: entry.scope(),
                    expose: entry.effective_expose(),
                },
                router: axum::Router::new(),
                projection: MountProjection {
                    caller: Some(entry.client_id.clone()),
                    issues: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                },
                catalog: GatewayCatalog::blank(
                    Arc::clone(store),
                    mcpstore::ScopeRef::Store,
                    None,
                    None,
                ),
            },
        )
    }

    /// A live runtime-owned scope mount: caller-less, agent scope fingerprint.
    fn scope_mount(
        store: &std::sync::Arc<mcpstore::MCPStore>,
        agent_id: &str,
    ) -> (String, LiveMount) {
        (
            format!("/mcp/{agent_id}"),
            LiveMount {
                fingerprint: MountFingerprint {
                    scope: mcpstore::ScopeRef::Agent {
                        agent_id: agent_id.to_string(),
                    },
                    expose: ExposeConfig::default(),
                },
                router: axum::Router::new(),
                projection: MountProjection {
                    caller: None,
                    issues: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                },
                catalog: GatewayCatalog::blank(
                    Arc::clone(store),
                    mcpstore::ScopeRef::Agent {
                        agent_id: agent_id.to_string(),
                    },
                    None,
                    None,
                ),
            },
        )
    }

    fn running_with(
        entries: &[client_wire::WiredEntry],
        scope_agents: &[&str],
    ) -> std::sync::Arc<std::sync::RwLock<std::collections::HashMap<String, LiveMount>>> {
        let store = Arc::new(
            mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
                store: Some(mcpstore::JsonStoreConfig::memory()),
                ..mcpstore::StoreOptions::default()
            })
            .expect("memory store for mount planning"),
        );
        let mut map = entries
            .iter()
            .map(|entry| wired_mount(&store, entry))
            .collect::<std::collections::HashMap<_, _>>();
        for agent_id in scope_agents {
            let (path, mount) = scope_mount(&store, agent_id);
            map.insert(path, mount);
        }
        Arc::new(std::sync::RwLock::new(map))
    }

    fn plan_of(
        mounts: &std::sync::Arc<std::sync::RwLock<std::collections::HashMap<String, LiveMount>>>,
        entries: Vec<client_wire::WiredEntry>,
    ) -> MountPlan {
        plan_mount_changes(
            mounts,
            &WiredState { entries },
            &std::collections::HashSet::from(["/mcp".to_string()]),
        )
    }

    #[test]
    fn mount_dispatch_never_routes_an_inactive_client_to_the_generic_mount() {
        let mounts = running_with(&[entry("claude", false)], &[]);
        // Inject the generic `/mcp` mount alongside the wired client.
        {
            let store = Arc::new(
                mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
                    store: Some(mcpstore::JsonStoreConfig::memory()),
                    ..mcpstore::StoreOptions::default()
                })
                .expect("memory store"),
            );
            let mut map = mounts.write().unwrap();
            map.insert(
                "/mcp".into(),
                LiveMount {
                    fingerprint: MountFingerprint {
                        scope: mcpstore::ScopeRef::Store,
                        expose: ExposeConfig::default(),
                    },
                    router: axum::Router::new(),
                    projection: MountProjection {
                        caller: None,
                        issues: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                    },
                    catalog: GatewayCatalog::blank(
                        Arc::clone(&store),
                        mcpstore::ScopeRef::Store,
                        None,
                        None,
                    ),
                },
            );
            let selected = select_mount("/mcp/claude", &map).expect("mount");
            assert_eq!(selected.projection.caller.as_deref(), Some("claude"));
            let selected = select_mount("/mcp", &map).expect("generic");
            assert_eq!(selected.projection.caller, None);
            assert!(select_mount("/mcp/inactive", &map).is_none());
            assert!(select_mount("/mcp/claude/other", &map).is_none());

            // Each mount's FS catalog route selects that mount alone.
            let selected = select_mount("/mcp/claude/fs-catalog", &map).expect("client catalog");
            assert_eq!(selected.projection.caller.as_deref(), Some("claude"));
            let selected = select_mount("/mcp/fs-catalog", &map).expect("generic catalog");
            assert_eq!(selected.projection.caller, None);
            assert!(select_mount("/mcp/inactive/fs-catalog", &map).is_none());
            assert!(select_mount("/mcp/claude/fs-catalog/other", &map).is_none());
        }

        // Empty ledger must not prune the generic mount.
        let (adds, rebuilds, removes) = plan_of(&mounts, vec![]);
        assert!(adds.is_empty() && rebuilds.is_empty());
        assert_eq!(removes, ["/mcp/claude"]);
    }

    #[test]
    fn plan_adds_new_and_removes_gone() {
        let mounts = running_with(&[entry("agent-a", false)], &[]);
        let (adds, rebuilds, removes) = plan_of(
            &mounts,
            vec![entry("agent-a", false), entry("agent-b", false)],
        );
        assert_eq!(
            adds.iter()
                .map(|e| e.client_id.as_str())
                .collect::<Vec<_>>(),
            ["agent-b"]
        );
        assert!(rebuilds.is_empty());
        assert_eq!(removes, Vec::<String>::new());

        let (adds, rebuilds, removes) = plan_of(&mounts, vec![]);
        assert!(adds.is_empty() && rebuilds.is_empty());
        assert_eq!(removes, ["/mcp/agent-a"]);
    }

    #[test]
    fn plan_spares_runtime_owned_scopes_absent_from_the_ledger() {
        // A hot-added scope mount (/mcp/hot-a, caller-less) with no ledger
        // record lives alongside a wired client mount: runtime-owned paths
        // survive the ledger diff, unknown client mounts still prune.
        let mounts = running_with(&[entry("agent-a", false)], &["hot-a"]);
        let keep = std::collections::HashSet::from([
            "/mcp".to_string(),
            "/mcp/hot-a".to_string(),
        ]);
        let (adds, rebuilds, removes) =
            plan_mount_changes(&mounts, &WiredState::default(), &keep);
        assert!(adds.is_empty() && rebuilds.is_empty());
        assert_eq!(removes, ["/mcp/agent-a"]);
    }

    #[test]
    fn scope_claims_only_caller_less_launch_scopes() {
        // A launch scope sharing its path with a wired client mount is
        // ledger-governed, not runtime-owned; a scope mount the build actually
        // created is claimed; a skipped build claims nothing.
        let store = Arc::new(
            mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
                store: Some(mcpstore::JsonStoreConfig::memory()),
                ..mcpstore::StoreOptions::default()
            })
            .expect("memory store for claim planning"),
        );
        let mounted = [
            wired_mount(&store, &entry("claude", false)),
            scope_mount(&store, "solo"),
        ]
        .into_iter()
        .collect::<std::collections::HashMap<_, _>>();
        let claims = scope_claims(
            &mounted,
            &["claude".to_string(), "solo".to_string(), "absent".to_string()],
        );
        assert_eq!(
            claims,
            std::collections::BTreeSet::from(["/mcp/solo".to_string()]),
            "only the caller-less scope mount is runtime-owned"
        );
    }

    #[test]
    fn plan_rebuilds_on_fingerprint_drift() {
        let mounts = running_with(&[entry("agent-a", false)], &[]);
        // same client, exposure flipped → rebuild, not keep
        let (adds, rebuilds, removes) = plan_of(&mounts, vec![entry("agent-a", true)]);
        assert!(adds.is_empty() && removes.is_empty());
        assert_eq!(rebuilds.len(), 1);
        assert_eq!(rebuilds[0].client_id, "agent-a");
    }

    #[test]
    fn ledger_read_states() {
        let dir =
            std::env::temp_dir().join(format!("gateway-reconcile-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("gateway-wired.json");

        // missing ledger reads as Missing
        assert!(matches!(read_wired_ledger(&path), LedgerRead::Missing));

        // valid ledger reads as State
        std::fs::write(&path, br#"{"entries":[]}"#).expect("write ledger");
        assert!(matches!(read_wired_ledger(&path), LedgerRead::State(_)));

        // corrupt ledger reads as Unreadable
        std::fs::write(&path, b"{not json").expect("write corrupt ledger");
        assert!(matches!(
            read_wired_ledger(&path),
            LedgerRead::Unreadable(_)
        ));

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// P1-B, publish failure: a failed projection republish inside the
    /// protected commit keeps the committed mount and the previous
    /// projections — never an emptied view while mounts still serve.
    #[tokio::test]
    async fn poisoned_registry_publish_recovers_and_lands() {
        let dir = std::env::temp_dir().join(format!(
            "gateway-publish-failure-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = Arc::new(
            mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
                config_path: Some(dir.join("mcp.json").display().to_string()),
                store: Some(mcpstore::JsonStoreConfig::memory()),
                ..mcpstore::StoreOptions::default()
            })
            .expect("memory store"),
        );
        let runtime = GatewayRuntime::build(
            Arc::clone(&store),
            crate::gateway::GatewayOptions::default(),
            None,
        )
        .await
        .expect("runtime builds");
        let baseline = runtime
            .mounts
            .projections
            .read()
            .map(|view| view.len())
            .unwrap_or_default();
        assert!(baseline > 0, "the build published the generic mount");

        // Poison the projection registry: publication must recover the
        // guard and still land the commit's mount in the view.
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = runtime.mounts.projections.write().expect("fresh registry");
            panic!("poison the projection registry");
        }));
        assert!(poisoned.is_err());

        let committed = runtime
            .commit_mounts(|reconciler| {
                let (path, mount) = scope_mount(&store, "poison");
                reconciler.insert_mount(path, mount);
                reconciler.publish();
                Ok(())
            })
            .await;
        assert!(committed.is_ok(), "publish never fails the commit");
        {
            let map = runtime.mounts.mounts.read().expect("registry untouched");
            assert!(map.contains_key("/mcp/poison"), "the commit stays installed");
        }
        // The poisoned publish recovers the guard and lands: the view carries
        // the newly mounted path (baseline + 1) — never an empty table and
        // never a stale one.
        let view = runtime
            .mounts
            .projections
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        assert_eq!(
            view.len(),
            baseline + 1,
            "a poisoned publish recovers and publishes the new mount"
        );
    }

    /// P1-3, dispatch through a poisoned mount table: the registry's map is
    /// structurally intact, so dispatch recovers the guard instead of
    /// serving phantom 404s, health keeps counting, and a commit through the
    /// poisoned table still lands and is immediately routable — success
    /// means readable, everywhere.
    #[tokio::test]
    async fn poisoned_mount_table_keeps_serving_and_takes_commits() {
        let dir = std::env::temp_dir().join(format!(
            "gateway-table-poison-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = Arc::new(
            mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
                config_path: Some(dir.join("mcp.json").display().to_string()),
                store: Some(mcpstore::JsonStoreConfig::memory()),
                ..mcpstore::StoreOptions::default()
            })
            .expect("memory store"),
        );
        let runtime = GatewayRuntime::build(
            Arc::clone(&store),
            crate::gateway::GatewayOptions::default(),
            None,
        )
        .await
        .expect("runtime builds");
        async fn serves(router: &axum::Router, path: &'static str) -> axum::http::StatusCode {
            let response = router
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(path)
                        .body(axum::body::Body::empty())
                        .expect("request"),
                )
                .await
                .expect("router service is infallible");
            response.status()
        }
        // Dispatch resolves the generic mount: GET without an MCP session is
        // rejected by the protocol layer (400), but the routing miss that a
        // poisoned table used to produce is 404 — that is the signal here.
        assert_ne!(
            serves(&runtime.router, "/mcp").await,
            axum::http::StatusCode::NOT_FOUND
        );

        // Poison the mount table the way a mid-commit panic used to.
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = runtime.mounts.mounts.write().expect("fresh registry");
            panic!("poison the mount table");
        }));
        assert!(poisoned.is_err());

        // Dispatch recovers: the generic mount keeps serving — the poisoned
        // lock must not read as "no routes".
        assert_ne!(
            serves(&runtime.router, "/mcp").await,
            axum::http::StatusCode::NOT_FOUND,
            "a poisoned table must not 404 the mounts it still holds"
        );
        // A commit through the poisoned table lands and is routable at once.
        let committed = runtime
            .commit_mounts(|reconciler| {
                let (path, mut mount) = scope_mount(&store, "afterpoison");
                // Dispatch serves through the mount's own router; give it an
                // answering fallback so "routable" reads as 200, not the empty
                // router's own 404.
                mount.router = mount.router.fallback(|| async { "mounted" });
                reconciler.insert_mount(path, mount);
                reconciler.publish();
                Ok(())
            })
            .await;
        assert!(committed.is_ok(), "a commit survives the poisoned table");
        assert_eq!(
            serves(&runtime.router, "/mcp/afterpoison").await,
            axum::http::StatusCode::OK,
            "a successful commit return means the new mount is routable"
        );
    }
}
