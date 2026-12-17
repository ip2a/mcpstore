use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use crate::gateway::{GatewayBoot, GatewayLaunchDescriptor, GatewayOptions};
use axum::{
    extract::State,
    http::{Method, Uri},
    routing::{delete, get, post, put},
    Router,
};
use mcpstore::{
    client_config::{import_selected_services, inspect_client_config},
    config::{ConfigManager, ScopeDescriptor},
    AuthFlow, InstanceId, MCPStore, McpCompletionRequest, OpenApiBundleOptions,
    OpenApiImportOptions, OpenApiRefCachePolicy, PromptRoutePatch, ResourceRoutePatch,
    ResourceTemplateRoutePatch, ScopeRef, ScopeView, ServerConfig, ServiceRoutePatch,
    ToolRoutePatch,
};
use serde_json::json;
#[cfg(test)]
use serde_json::Value;
use tower_http::cors::CorsLayer;

mod app;
mod auth;
mod callback_ports;
pub(crate) mod client;
mod client_document;
mod config_ops;
mod envelope;
mod filesystem;
mod hosts;
mod kv;
mod openapi;
pub(crate) mod panel_auth;
mod panel_settings;
mod parse;
mod plugins;
mod service;
mod services_market;
mod session;
mod telemetry;

use envelope::{success, ApiError, ApiResult};

use parse::{
    extract_prompt_args, extract_prompt_name, extract_tool_args, extract_tool_name,
    parse_scope_ref, ScopeQuery, ServiceListQuery,
};

/// What a panel-local handler needs from its host process. The daemon's
/// [`ApiState`] and the standalone web panel's [`PanelState`] both provide it;
/// [`PanelCtx::daemon`] tells them apart — `Some` in the daemon (local imports
/// land in-process), `None` in the web panel (the local daemon is reached over
/// HTTP like any other host).
pub(crate) trait PanelCtx: Send + Sync + 'static {
    fn config_manager(&self) -> &ConfigManager;
    fn daemon(&self) -> Option<&MCPStore>;
    fn daemon_state(&self) -> Option<&ApiState> {
        None
    }
    fn http_client(&self) -> &reqwest::Client;
}

#[derive(Clone)]
pub struct ApiState {
    callback_ports: Arc<callback_ports::CallbackPorts>,
    store: Arc<MCPStore>,
    gateway: Arc<Mutex<Option<GatewayProcess>>>,
    /// The only MCP backend. Proxy children borrow it through the internal
    /// authenticated HTTP face; their lifetime never owns this runtime.
    gateway_backend: Arc<Mutex<GatewayBackendSlot>>,
    gateway_token: Arc<String>,
    /// Boot progress outlives the child handle so failures remain visible to status polls.
    gateway_boot: Arc<Mutex<Option<GatewayBoot>>>,
    /// Serializes gateway start/stop and backend creation. Status/descriptor
    /// reads stay outside.
    gateway_launch: Arc<tokio::sync::Mutex<()>>,
    /// Host-side telemetry persistence for history/detail/stats queries. The
    /// recording path goes through the store's sink; queries need the concrete type.
    telemetry: Arc<Mutex<Option<std::sync::Arc<crate::telemetry::TelemetryLog>>>>,
    http_client: reqwest::Client,
}

/// State of the standalone web panel process: no embedded store, panel assets
/// on local disk, every daemon — including the local one — reached over HTTP.
#[derive(Clone)]
pub(crate) struct PanelState {
    config_manager: Arc<ConfigManager>,
    http_client: reqwest::Client,
}

impl PanelState {
    pub(crate) fn new(config_manager: Arc<ConfigManager>) -> Self {
        Self {
            config_manager,
            http_client: host_http_client(),
        }
    }
}

impl PanelCtx for ApiState {
    fn config_manager(&self) -> &ConfigManager {
        self.store.config_manager()
    }

    fn daemon(&self) -> Option<&MCPStore> {
        Some(&self.store)
    }

    fn daemon_state(&self) -> Option<&ApiState> {
        Some(self)
    }

    fn http_client(&self) -> &reqwest::Client {
        &self.http_client
    }
}

impl PanelCtx for PanelState {
    fn config_manager(&self) -> &ConfigManager {
        &self.config_manager
    }

    fn daemon(&self) -> Option<&MCPStore> {
        None
    }

    fn http_client(&self) -> &reqwest::Client {
        &self.http_client
    }
}

/// One-time panel asset adoption at panel startup: a panel-settings.json from
/// before the hosts move adopts the daemon config's `[hosts]` section. Doing
/// it at boot keeps the request-routing hot path read-only.
pub(crate) fn adopt_panel_settings(manager: &ConfigManager) -> Result<(), String> {
    let _persistence = panel_settings::persistence_lock();
    panel_settings::load_or_migrate(manager).map(|_| ())
}

pub(crate) use panel_settings::panel_settings_path;

fn host_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("host routing HTTP client configuration is valid")
}

/// A thin gateway proxy child (`mcpstore gateway`) spawned by POST /gateway/start.
/// The routed-call log stays in the daemon backend and is read through the proxy.
struct GatewayProcess {
    child: tokio::process::Child,
    pid: u32,
    /// The launch generation this child was spawned under: stop/failure
    /// bookkeeping uses it to undo exactly its own backend registration.
    generation: u64,
    /// Management URL of the child's /calls route.
    calls_url: String,
    /// Management URL of the child's /projection route.
    projection_url: String,
    descriptor: GatewayLaunchDescriptor,
    summary: serde_json::Value,
}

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
    /// The runtime later requests and internal routes serve against.
    pub(super) fn runtime(&self) -> Option<Arc<crate::commands::gateway_cmd::GatewayRuntime>> {
        self.runtime.clone()
    }

    /// What one lock acquisition sees. `Unwinding` takes precedence over the
    /// runtime it targets: taking the object is the adjudication point, so a
    /// reader that arrives while a failed launch's unwind is still deleting
    /// from the table receives the signal instead of the half-unwound
    /// runtime — it waits outside the lock and re-enters. Only an
    /// acquisition that sees no in-flight unwind may take the runtime.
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

/// Resolve `(service_name, scope)` to an instance_id; 404 when the service isn't declared in that scope.
/// New-style URLs address by service name + scope; instance_id stays internal to the API layer and is no longer exposed to users.
async fn resolve_instance(
    state: &ApiState,
    service_name: &str,
    scope: &ScopeRef,
) -> ApiResult<InstanceId> {
    state
        .store
        .instance_id_for_scope(service_name, scope)
        .await
        .map_err(|error| {
            if error.code() == mcpstore::error::FailureCode::ServiceNotFound {
                ApiError::not_found(
                    mcpstore::error::FailureCode::ServiceNotFound,
                    format!("Service {service_name} is not declared in this scope"),
                    Some("service_name"),
                    Some(json!({
                        "service_name": service_name,
                        "scope": serde_json::to_value(scope).unwrap_or(serde_json::Value::Null),
                    })),
                )
            } else {
                ApiError::from_store(error)
            }
        })
}

/// Build the daemon-shared ApiState.
pub fn state_for_store(store: Arc<MCPStore>) -> Arc<ApiState> {
    Arc::new(ApiState {
        callback_ports: Default::default(),
        store,
        gateway: Arc::new(Mutex::new(None)),
        gateway_backend: Arc::new(Mutex::new(GatewayBackendSlot::default())),
        gateway_token: Arc::new(random_gateway_token()),
        gateway_boot: Arc::new(Mutex::new(None)),
        gateway_launch: Arc::new(tokio::sync::Mutex::new(())),
        telemetry: Arc::new(Mutex::new(None)),
        http_client: host_http_client(),
    })
}

fn random_gateway_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl ApiState {
    pub(crate) fn set_telemetry(&self, log: std::sync::Arc<crate::telemetry::TelemetryLog>) {
        *self.telemetry.lock().unwrap() = Some(log);
    }

    pub(crate) fn telemetry(&self) -> Option<std::sync::Arc<crate::telemetry::TelemetryLog>> {
        self.telemetry.lock().unwrap().clone()
    }
}

pub fn router_for_store(store: Arc<MCPStore>, prefix: &str) -> Router {
    full_router(state_for_store(store), prefix)
}

/// App plane: panel-local operations plus selected-host resource forwarding.
pub fn app_router(state: Arc<ApiState>) -> Router {
    let resources = resource_routes(Arc::clone(&state))
        .merge(core_routes(Arc::clone(&state)))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&state),
            hosts::route_selected_host::<ApiState>,
        ));
    // Cross-resource import orchestrates in the handler: read the client
    // config on this host, then write parsed definitions to the selected
    // daemon. It neither proxies the whole request nor rejects the selector.
    let orchestrated_import = Router::new()
        .route(
            "/client-config/import",
            post(client::client_config_import::<ApiState>),
        )
        .with_state(Arc::clone(&state));
    app_routes::<ApiState>()
        .layer(axum::middleware::from_fn(hosts::reject_selected_host))
        .with_state(state)
        .merge(resources)
        .merge(orchestrated_import)
        .layer(CorsLayer::permissive())
}

/// Router of the standalone web panel: panel-local operations answer locally,
/// everything else forwards to a daemon — a selector routes to that host, and
/// without a selector the panel's "local" entry is the target. No embedded
/// store anywhere: a missing or unreachable daemon is a loud 503.
pub(crate) fn panel_router<T: PanelCtx>(state: Arc<T>) -> Router {
    let app = app_routes::<T>()
        .layer(axum::middleware::from_fn(hosts::reject_selected_host))
        .with_state(Arc::clone(&state));
    let import = Router::new()
        .route(
            "/client-config/import",
            post(client::client_config_import::<T>),
        )
        .with_state(Arc::clone(&state));
    let forward = Router::<Arc<T>>::new()
        .fallback(hosts::forward_any::<T>)
        .with_state(Arc::clone(&state));
    app.merge(import)
        .merge(forward)
        .layer(CorsLayer::permissive())
}

/// Core plane: daemon business and resource-local app operations.
pub fn core_router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/health", get(app::health))
        .route("/v1/daemon/meta", get(app::daemon_meta))
        .route("/v1/daemon/status", get(app::daemon_status))
        .with_state(state.clone())
        .merge(client::gateway_internal_router(Arc::clone(&state)))
        .merge(resource_routes(Arc::clone(&state)))
        .merge(core_routes(state))
        .fallback(not_found_fallback)
        .layer(CorsLayer::permissive())
}

/// Every unmatched daemon route answers the unified envelope: the axum
/// default (an empty 404 body) tells the panel's aggregate error banner
/// nothing about what was actually missed.
async fn not_found_fallback(method: Method, uri: Uri) -> ApiError {
    ApiError::not_found(
        mcpstore::error::FailureCode::RouteNotFound,
        format!("No route for {} {}", method, uri.path()),
        None,
        Some(json!({ "path": uri.path() })),
    )
}

fn full_router(state: Arc<ApiState>, prefix: &str) -> Router {
    let full = app_routes::<ApiState>()
        .with_state(Arc::clone(&state))
        .merge(resource_routes(Arc::clone(&state)))
        .merge(core_routes(Arc::clone(&state)))
        .merge(
            Router::new()
                .route(
                    "/client-config/import",
                    post(client::client_config_import::<ApiState>),
                )
                .with_state(Arc::clone(&state)),
        )
        .fallback(not_found_fallback)
        .layer(CorsLayer::permissive());
    if prefix.is_empty() {
        full
    } else {
        Router::new().nest(prefix, full)
    }
}

fn app_routes<T: PanelCtx>() -> Router<Arc<T>> {
    Router::new()
        .route("/health", get(app::health::<T>))
        .route("/v1/meta", get(app::meta::<T>))
        .route("/v1/settings", put(app::update_settings::<T>))
        .route("/v1/hosts/:name/status", get(hosts::host_status::<T>))
        .route("/clients/:id/version", get(client::client_version))
        .route(
            "/clients/:id/document",
            get(client_document::read::<T>).post(client_document::mutate::<T>),
        )
        .route("/clients", get(client::clients_list::<T>))
        .route(
            "/filesystem/directories",
            get(filesystem::directories_list::<T>),
        )
        .route("/plugins", get(plugins::plugins_list::<T>))
        .route("/plugins/market", get(plugins::plugins_market::<T>))
        .route(
            "/plugins/market/refresh",
            post(plugins::plugins_market_refresh::<T>),
        )
        .route(
            "/plugins/market/services",
            get(services_market::services_market_featured),
        )
        .route(
            "/plugins/market/services/registry",
            get(services_market::services_market_registry),
        )
        .route("/plugins/detect", post(plugins::plugins_detect::<T>))
        .route("/plugins/:id/install", post(plugins::plugin_install::<T>))
        .route("/plugins/:id/update", post(plugins::plugin_update::<T>))
        .route(
            "/plugins/:id/uninstall",
            post(plugins::plugin_uninstall::<T>),
        )
        .route("/plugins/:id/enable", post(plugins::plugin_enable::<T>))
        .route("/plugins/:id/disable", post(plugins::plugin_disable::<T>))
        .route("/plugins/:id/icon", get(plugins::plugin_icon::<T>))
        .route("/gateway/wired", get(client::gateway_wired::<T>))
        .route("/gateway/wire", post(client::gateway_wire::<T>))
        .route("/gateway/unwire", post(client::gateway_unwire::<T>))
}

fn resource_routes(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/config", get(service::store_show_config))
        .route("/config/reset", post(service::store_reset_config))
        .route("/gateway/descriptor", get(client::gateway_descriptor))
        .route("/gateway/status", get(client::gateway_status))
        .route("/gateway/requests", get(client::gateway_requests))
        .route("/gateway/projection", get(client::gateway_projection))
        .route(
            "/gateway/requests/history",
            get(telemetry::requests_history),
        )
        .route(
            "/gateway/requests/detail/:id",
            get(telemetry::request_detail),
        )
        .route("/gateway/stats", get(telemetry::usage_stats))
        .route("/gateway/stats/daily", get(telemetry::usage_stats_daily))
        .route(
            "/gateway/stats/heatmap",
            get(telemetry::usage_stats_heatmap),
        )
        .route(
            "/gateway/stats/frame-activity",
            get(telemetry::frame_activity_stats),
        )
        .route(
            "/gateway/stats/frame-activity-by-service",
            get(telemetry::frame_activity_by_service),
        )
        .route(
            "/gateway/stats/frame-activity-by-method",
            get(telemetry::frame_activity_by_method),
        )
        .route("/gateway/frames/sessions", get(telemetry::frame_sessions))
        .route("/gateway/frames/history", get(telemetry::frame_history))
        .route("/gateway/frames/recent", get(telemetry::frame_recent))
        .route("/gateway/frames/call/:id", get(telemetry::call_frames))
        .route("/gateway/frames/detail/:id", get(telemetry::frame_detail))
        .route("/gateway/start", post(client::gateway_start))
        .route("/gateway/ensure", post(client::gateway_ensure))
        .route("/gateway/stop", post(client::gateway_stop))
        .route("/kv/health", get(kv::health))
        .route("/kv/inspect", get(kv::inspect))
        .route("/kv/switch", post(kv::switch))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            audit_mutations,
        ))
        .with_state(state)
}

fn core_routes(state: Arc<ApiState>) -> Router {
    Router::new()
        .route("/mcpfs/list", get(filesystem::mcpfs_list))
        .route("/mcpfs/status", get(filesystem::mcpfs_status))
        .route("/mcpfs/manage", post(filesystem::mcpfs_manage))
        // ===== agents / scopes =====
        .route("/agents/list", get(service::list_agents))
        .route("/agents/:agent_id", get(service::agent_info))
        .route("/scopes/list", get(service::scopes_list))
        .route("/scopes/all", get(service::scope_info_all))
        .route("/scopes/store", get(service::scope_info_store))
        .route("/scopes/agents", post(service::create_agent_shell))
        .route(
            "/scopes/agents/:agent_id",
            get(service::scope_info_agent).delete(service::remove_agent_shell),
        )
        .route(
            "/scopes/agents/:agent_id/config",
            get(service::agent_show_config),
        )
        .route(
            "/scopes/agents/:agent_id/reset",
            post(service::agent_reset_config),
        )
        // ===== services: service definitions (root-level CRUD) + service info =====
        .route("/services/list", get(service::service_list_services))
        .route(
            "/services/:service_name",
            get(service::service_info)
                .post(service::add_service_definition)
                .put(service::update_service_definition)
                .delete(service::remove_service_definition),
        )
        // ===== services: lifecycle / status (service name + scope addressing) =====
        .route("/services/:service_name/state", get(service::service_state))
        .route(
            "/services/:service_name/connect",
            post(service::service_connect),
        )
        .route(
            "/services/:service_name/disconnect",
            post(service::service_disconnect),
        )
        .route(
            "/services/:service_name/restart",
            post(service::service_restart),
        )
        .route("/services/:service_name/wait", get(service::service_wait))
        .route("/services/:service_name/check", get(service::service_check))
        // ===== tools: service-nested form + top-level form =====
        .route(
            "/services/:service_name/tools/list",
            get(service::service_list_tools),
        )
        .route(
            "/services/:service_name/tools/call",
            post(service::service_call_tool),
        )
        .route("/tools/list", get(service::tools_list))
        .route("/tools/call", post(service::tools_call))
        // ===== scope-wide catalogs: one page per scope (entries carry instance identity) =====
        .route("/prompts/list", get(service::prompts_list))
        .route("/resources/list", get(service::resources_list))
        // ===== resources / prompts (service name + scope addressing) =====
        .route(
            "/services/:service_name/resources/list",
            get(service::service_list_resources),
        )
        .route(
            "/services/:service_name/resources/templates",
            get(service::service_list_resource_templates),
        )
        .route(
            "/services/:service_name/resources/read",
            get(service::service_read_resource),
        )
        .route(
            "/services/:service_name/prompts/list",
            get(service::service_list_prompts),
        )
        .route(
            "/services/:service_name/prompts/get",
            post(service::service_get_prompt),
        )
        // ===== services: scope declarations =====
        .route(
            "/services/:service_name/scopes/store",
            put(service::declare_store_scope).delete(service::remove_store_scope),
        )
        .route(
            "/services/:service_name/scopes/auth",
            put(service::patch_service_scope_auth),
        )
        .route(
            "/services/:service_name/scopes/descriptor",
            get(service::get_service_scope_descriptor),
        )
        .route(
            "/services/:service_name/scopes/agents/:agent_id",
            put(service::declare_agent_scope).delete(service::remove_agent_scope),
        )
        // ===== sessions (collapsed to a single form: session_key via query/body) =====
        .route("/sessions/create", post(session::session_create))
        .route("/sessions/get", get(session::session_get))
        .route("/sessions/find", get(session::session_find))
        .route("/sessions/list", get(session::session_list))
        .route("/sessions/snapshot", get(session::session_export_snapshot))
        .route(
            "/sessions/snapshot/import",
            post(session::session_import_snapshot),
        )
        .route("/sessions/status", get(session::session_status))
        .route("/sessions/close", post(session::session_close))
        .route("/sessions/extend", post(session::session_extend))
        .route(
            "/sessions/bind_service",
            post(session::session_bind_service),
        )
        .route(
            "/sessions/unbind_service",
            post(session::session_unbind_service),
        )
        .route(
            "/sessions/list_services",
            get(session::session_list_services),
        )
        .route("/sessions/list_tools", get(session::session_list_tools))
        .route("/sessions/call_tool", post(session::session_call_tool))
        .route("/sessions/state/list", get(session::session_list_state))
        .route(
            "/sessions/state/value",
            get(session::session_get_state_value),
        )
        .route("/sessions/state/set", post(session::session_set_state))
        .route(
            "/sessions/state/delete",
            post(session::session_delete_state),
        )
        .route("/sessions/state/clear", post(session::session_clear_state))
        // ===== tool policy / route rules / completions / resource subscriptions (service name + scope addressing) =====
        .route(
            "/services/:service_name/tool-policy",
            get(service::service_get_tool_policy)
                .put(service::service_set_tool_policy)
                .delete(service::service_clear_tool_policy),
        )
        .route("/tool_routes", get(service::store_list_tool_routes))
        .route(
            "/services/:service_name/tool_routes/:tool_name",
            get(service::service_get_tool_route)
                .put(service::service_set_tool_route)
                .delete(service::service_remove_tool_route),
        )
        // ===== config management =====
        .route("/config/export", get(config_ops::config_export))
        .route("/config/reload", post(config_ops::config_reload))
        .route("/config/import", post(config_ops::config_import))
        .route("/prompt_routes", get(service::store_list_prompt_routes))
        .route(
            "/services/:service_name/prompt_routes/:prompt_name",
            get(service::service_get_prompt_route)
                .put(service::service_set_prompt_route)
                .delete(service::service_remove_prompt_route),
        )
        .route("/resource_routes", get(service::store_list_resource_routes))
        .route(
            "/services/:service_name/resource_routes",
            get(service::service_get_resource_route)
                .put(service::service_set_resource_route)
                .delete(service::service_remove_resource_route),
        )
        .route(
            "/resource_template_routes",
            get(service::store_list_resource_template_routes),
        )
        .route(
            "/services/:service_name/resource_template_routes",
            get(service::service_get_resource_template_route)
                .put(service::service_set_resource_template_route)
                .delete(service::service_remove_resource_template_route),
        )
        .route(
            "/services/:service_name/service_route",
            get(service::service_get_service_route)
                .put(service::service_set_service_route)
                .delete(service::service_remove_service_route),
        )
        .route(
            "/services/:service_name/completions",
            post(service::service_complete_argument),
        )
        .route(
            "/services/:service_name/resources/subscribe",
            post(service::service_subscribe_resource),
        )
        .route(
            "/services/:service_name/resources/unsubscribe",
            post(service::service_unsubscribe_resource),
        )
        // ===== OAuth (service name + scope addressing) =====
        .route(
            "/services/:service_name/auth",
            get(auth::service_auth_status),
        )
        .route(
            "/services/:service_name/auth/start",
            post(auth::service_auth_start),
        )
        .route(
            "/services/:service_name/auth/callback",
            get(auth::service_auth_callback_get).post(auth::service_auth_callback_post),
        )
        .route(
            "/services/:service_name/auth/refresh",
            post(auth::service_auth_refresh),
        )
        .route(
            "/services/:service_name/auth/logout",
            post(auth::service_auth_logout),
        )
        .route(
            "/services/:service_name/auth/client-secret",
            post(auth::service_auth_save_client_secret),
        )
        .route(
            "/services/:service_name/auth/client-secret",
            delete(auth::service_auth_clear_client_secret),
        )
        .route(
            "/services/:service_name/auth/private-key",
            post(auth::service_auth_save_private_key),
        )
        .route(
            "/services/:service_name/auth/private-key",
            delete(auth::service_auth_clear_private_key),
        )
        .route(
            "/services/:service_name/auth/scope-upgrade",
            post(auth::service_auth_scope_upgrade),
        )
        // ===== OpenAPI import (kept) =====
        .route("/openapi_imports", get(openapi::store_list_openapi_imports))
        .route(
            "/openapi_imports/:name",
            get(openapi::store_get_openapi_import_by_path),
        )
        .route(
            "/openapi_imports/:name/import",
            post(openapi::store_import_openapi_by_path),
        )
        .route(
            "/openapi_imports/bundle",
            post(openapi::store_bundle_openapi),
        )
        .route(
            "/openapi_imports/bundle_artifact",
            post(openapi::store_bundle_openapi_artifact),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            audit_mutations,
        ))
        .with_state(state)
}

/// Audit every mutating API operation (POST/PUT/DELETE on the app and core planes)
/// into request telemetry: method, path, query, body, duration, HTTP outcome.
/// Read-only calls are not recorded. The request body is buffered once so the
/// handler sees the same bytes; 2 MiB cap matches the existing API payloads.
async fn audit_mutations(
    State(state): State<Arc<ApiState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if matches!(
        request.method(),
        &axum::http::Method::GET | &axum::http::Method::HEAD | &axum::http::Method::OPTIONS
    ) {
        return next.run(request).await;
    }
    let Some(telemetry) = state.telemetry() else {
        return next.run(request).await;
    };
    let request_config = telemetry.requests();
    if !request_config.enabled || !request_config.capture_management {
        return next.run(request).await;
    }
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    // Never persist callback codes, CSRF state, client secrets or private keys.
    let capture_payload =
        request_config.capture_payload && !path.split('/').any(|part| part == "auth");
    let query = capture_payload
        .then(|| request.uri().query().map(str::to_string))
        .flatten();
    let (parts, body) = request.into_parts();
    let (body, body_text) = if capture_payload {
        let body = axum::body::to_bytes(body, 2 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let body_text = (!body.is_empty()).then(|| String::from_utf8_lossy(&body).into_owned());
        (axum::body::Body::from(body), body_text)
    } else {
        (body, None)
    };
    let started = std::time::Instant::now();
    let response = next
        .run(axum::extract::Request::from_parts(parts, body))
        .await;
    let mut record =
        mcpstore::telemetry::RequestRecord::new("management", format!("{method} {path}"));
    record.duration_ms = started.elapsed().as_millis() as i64;
    if capture_payload {
        record.args_json = Some(json!({ "query": query, "body": body_text }).to_string());
    }
    record.success = response.status().is_success();
    if !record.success {
        record.error_summary = Some(format!("HTTP {}", response.status().as_u16()));
    }
    telemetry.record(record);
    response
}

#[cfg(test)]
mod tests;
