use std::{process::Stdio, time::Duration};

use super::*;
use crate::gateway::{GatewayBootPhase, GATEWAY_BOOT_PREFIX};
use axum::{
    extract::{Path, Query},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use mcpstore::ScopeRef;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Deserialize)]
pub(super) struct ClientConfigImportRequest {
    client: String,
    path: String,
    names: Vec<String>,
    // Absent = the client's bound agent scope; "store" lands in the global store scope.
    scope: Option<String>,
}

#[derive(Deserialize, Clone, Default)]
pub(super) struct GatewayLaunchQuery {
    scope: Option<String>,
    agent_id: Option<String>,
    /// Extra dedicated agent mounts, comma-separated (`agent_scopes=a,b`).
    agent_scopes: Option<String>,
    instance_id: Option<InstanceId>,
    session_key: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    path: Option<String>,
    expose_session_state: Option<bool>,
    expose_tool: Option<bool>,
    expose_prompt: Option<bool>,
    expose_resource: Option<bool>,
    expose_openapi: Option<bool>,
    expose_service: Option<bool>,
    expose_kv: Option<bool>,
    expose_search: Option<bool>,
}

pub(super) async fn gateway_descriptor(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<GatewayLaunchQuery>,
) -> ApiResult {
    let options = gateway_options(&state, &query)?;
    Ok(success(
        "Gateway launch descriptor generated successfully",
        serde_json::to_value(options.launch_descriptor())
            .map_err(|error| ApiError::invalid_request(error.to_string()))?,
    ))
}

pub(super) async fn gateway_status(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<GatewayLaunchQuery>,
) -> ApiResult {
    let options = gateway_options(&state, &query)?;
    let descriptor = options.launch_descriptor();
    let (running, pid, summary, boot) = gateway_status_inner(&state)?;
    let starting = boot.as_ref().is_some_and(|boot| boot.phase.is_starting());
    // Separate resource reading for the gateway child: same sampler as the
    // daemon's self-observation, different process — attribution stays with
    // the PID reported here.
    let resources = match pid {
        Some(pid) => {
            let monitor = state.process_monitor();
            tokio::task::spawn_blocking(move || {
                monitor.sample_trees(&[pid]).get(&pid).cloned()
            })
            .await
            .unwrap_or(None)
        }
        None => None,
    };
    // The surfaces a running gateway actually serves (summary wins over the
    // query's defaults when a launch is live).
    let (served_scope, served_agents) = summary
        .as_ref()
        .and_then(|summary| {
            summary.get("scope").and_then(Value::as_str).and_then(|scope| {
                summary.get("agent_scopes").and_then(Value::as_array).map(
                    |agents: &Vec<Value>| {
                        (
                            scope.to_string(),
                            agents
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect::<Vec<String>>(),
                        )
                    },
                )
            })
        })
        .unwrap_or_else(|| {
            let scope = match &options.scope {
                ScopeRef::Store => "store".to_string(),
                ScopeRef::Agent { agent_id } => format!("agent:{agent_id}"),
            };
            (scope, options.agent_scopes.clone())
        });
    Ok(success(
        "Gateway status fetched successfully",
        json!({
            "running": running,
            "starting": starting,
            "pid": pid,
            "resources": resources,
            "host": options.host,
            "port": options.port,
            "path": options.path,
            "url": descriptor.url,
            "summary": summary,
            "boot": boot,
            "scope": served_scope,
            "agent_scopes": served_agents,
        }),
    ))
}

pub(super) async fn gateway_start(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<GatewayLaunchQuery>,
) -> ApiResult {
    // Running check, backend reuse, and spawn are serialized against stop and
    // concurrent starts. Readiness is supervised in the background.
    let _launch = state.gateway_launch.lock().await;
    let options = gateway_options(&state, &query)?;
    let descriptor = options.launch_descriptor();

    // A live child is never replaced: the start resolves against its
    // daemon-owned backend, hot-adding any requested scope the launch does
    // not yet serve — no restart, no dropped connections. All of this runs
    // without the launch's std lock held.
    let live_child = {
        let mut process = state
            .gateway
            .lock()
            .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?;
        let live = match process.as_mut().map(|existing| existing.child.try_wait()) {
            None => false,
            Some(Ok(None)) => true,
            Some(_) => false,
        };
        live.then(|| process.as_ref().map(|existing| existing.summary.clone())).flatten()
    };
    if let Some(summary_before) = live_child {
        let boot = current_gateway_boot(&state)?;
        let running = boot
            .as_ref()
            .is_some_and(|boot| boot.phase == GatewayBootPhase::Ready);
        if !running {
            let payload = state
                .gateway
                .lock()
                .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
                .as_ref()
                .map(|existing| gateway_payload(existing, false, boot))
                .unwrap_or_else(|| json!({ "running": false }));
            return Ok(success("Gateway is already starting", payload));
        }
        let changed = hot_ensure_scopes(&state, &options).await?;
        if changed {
            if let Some(existing) = state
                .gateway
                .lock()
                .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
                .as_mut()
            {
                existing.summary = gateway_summary(&options);
            }
        }
        let boot = current_gateway_boot(&state)?;
        let payload = state
            .gateway
            .lock()
            .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
            .as_ref()
            .map(|existing| gateway_payload(existing, true, boot.clone()))
            .unwrap_or_else(|| {
                json!({
                    "running": true,
                    "pid": null,
                    "url": descriptor.url,
                    "summary": if changed {
                        gateway_summary(&options)
                    } else {
                        summary_before
                    },
                    "boot": boot,
                })
            });
        return Ok(success(
            if changed {
                "Gateway is running; requested scopes are served"
            } else {
                "Gateway is already running"
            },
            payload,
        ));
    }

    // Cold start shares the ensure path's spawn (backend selection plus the
    // per-scope mount verification), then reports acceptance; readiness is
    // supervised in the background either way.
    start_gateway_locked(&state, &options).await?;
    let pid = state
        .gateway
        .lock()
        .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
        .as_ref()
        .map(|process| process.pid);
    let boot = current_gateway_boot(&state)?;
    let running = boot
        .as_ref()
        .is_some_and(|boot| boot.phase == GatewayBootPhase::Ready);
    let starting = boot.as_ref().is_some_and(|boot| boot.phase.is_starting());
    Ok(success(
        "Gateway start accepted",
        json!({
            "running": running,
            "starting": starting,
            "pid": pid,
            "url": descriptor.url,
            "summary": gateway_summary(&options),
            "boot": boot,
        }),
    ))
}

pub(super) async fn gateway_stop(State(state): State<Arc<ApiState>>) -> ApiResult {
    // Stop only the proxy. The daemon backend and all upstream connections
    // deliberately remain alive for the next launch.
    let _launch = state.gateway_launch.lock().await;
    let process = {
        let mut gateway = state
            .gateway
            .lock()
            .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?;
        gateway.take()
    };
    // An explicit stop of a launch that never became ready is a launch
    // failure: give the slot its displaced runtime back and unwind the
    // mounts the launch added to a reused runtime. Stopping a ready gateway
    // deliberately keeps the backend for the next launch.
    if let Some(process) = process.as_ref() {
        let ready = state
            .gateway_boot
            .lock()
            .ok()
            .and_then(|boot| boot.as_ref().map(|boot| boot.phase))
            .is_some_and(|phase| phase == GatewayBootPhase::Ready);
        if !ready {
            // Terminal BEFORE any await: a client that drops this request at
            // the unwind wait must not leave a starting boot behind — the
            // first query after the disconnect must see a terminal phase.
            let _ = set_gateway_boot(
                &state,
                GatewayBoot::failed("gateway stopped before it became ready"),
            );
            let restored = state
                .gateway_backend
                .lock()
                .ok()
                .and_then(|mut slot| slot.restore(process.generation));
            if let Some((restored, added, signal)) = restored {
                // Handover is await-free: the independent task becomes the
                // completion signal's producer, so a request dropped by its
                // client cannot strand the waiters — this request only holds
                // a wait handle.
                tokio::spawn(unwind_launch_added_task(
                    Arc::clone(&state.gateway_backend),
                    restored,
                    added,
                    Arc::clone(&signal),
                ));
                signal.wait().await;
            }
        }
    }
    clear_gateway_boot(&state)?;
    let Some(mut process) = process else {
        // The supervisor's harvester may have taken the process already and
        // spawned its unwind; the stop answer reflects completed cleanup. A
        // starting boot left behind by a dropped stop request must not
        // outlive its launch: make it terminal before settling.
        let boot = current_gateway_boot(&state)?;
        if boot.as_ref().is_some_and(|boot| boot.phase.is_starting()) {
            let _ = set_gateway_boot(
                &state,
                GatewayBoot::failed("gateway stopped before it became ready"),
            );
        }
        wait_backend_unwind_settled(&state).await;
        return Ok(success(
            "Gateway is not running",
            json!({ "running": false }),
        ));
    };
    let pid = process.pid;
    if process.child.try_wait().ok().flatten().is_none() {
        if let Err(error) = process.child.kill().await {
            return Err(ApiError::invalid_request(format!(
                "Failed to stop gateway: {error}"
            )));
        }
    }
    let _ = process.child.wait().await;
    Ok(success(
        "Gateway stopped",
        json!({ "running": false, "pid": pid }),
    ))
}

/// Build the backend once per daemon configuration. Proxy restarts reuse the
/// same runtime, including its mounts and call log; a changed projection
/// rebuilds only routers against the daemon's existing connection pool. The
/// returned flag says the runtime came from the slot: a launch that mounts
/// scopes on a reused runtime must report those additions to the slot, since
/// a failed launch must unwind exactly them. The runtime is not registered
/// here: a launch must only share a backend that already serves its scopes,
/// so registration belongs to the caller after verification.
pub(super) async fn ensure_gateway_backend(
    state: &ApiState,
    options: &GatewayOptions,
) -> Result<(Arc<crate::commands::gateway_cmd::GatewayRuntime>, bool), ApiError> {
    // Coverage must not adopt a mount a failed launch's unwind is about to
    // delete: one acquisition returns the runtime only when no unwind is in
    // flight against it.
    let runtime = loop {
        let observation = state
            .gateway_backend
            .lock()
            .map_err(|_| ApiError::internal("Gateway backend unavailable"))?
            .observe();
        match observation {
            BackendObservation::Ready(runtime) => break Some(runtime),
            BackendObservation::Unwinding(signal) => {
                signal.wait().await;
                if let Ok(mut slot) = state.gateway_backend.lock() {
                    slot.finish_unwind(&signal);
                }
            }
            BackendObservation::Absent => break None,
        }
    };
    if let Some(runtime) = runtime.filter(|runtime| runtime.matches(options)) {
        return Ok((runtime, true));
    }
    let reporter: crate::gateway::GatewayBootReporter = {
        let state = Arc::new(state.clone());
        Arc::new(move |boot| {
            if let Ok(mut current) = state.gateway_boot.lock() {
                *current = Some(boot);
            }
        })
    };
    crate::commands::gateway_cmd::GatewayRuntime::build(
        Arc::clone(&state.store),
        options.clone(),
        Some(reporter),
    )
    .await
    .map(|runtime| (runtime, false))
    .map_err(|error| ApiError::internal(format!("Failed to build gateway backend: {error}")))
}

/// While a gateway runs, satisfy the request's scopes against its daemon
/// backend without touching the proxy child: every scope it does not already
/// serve is hot-added as a dedicated mount. Returns whether the launch's
/// summary changed.
async fn hot_ensure_scopes(state: &ApiState, options: &GatewayOptions) -> Result<bool, ApiError> {
    // A lifecycle change must not verify its scope coverage against a mount
    // table an in-flight unwind is deleting from: one acquisition decides
    // between the runtime and the signal.
    let runtime = loop {
        let observation = state
            .gateway_backend
            .lock()
            .map_err(|_| ApiError::internal("Gateway backend unavailable"))?
            .observe();
        match observation {
            BackendObservation::Ready(runtime) => break runtime,
            BackendObservation::Unwinding(signal) => {
                signal.wait().await;
                if let Ok(mut slot) = state.gateway_backend.lock() {
                    slot.finish_unwind(&signal);
                }
            }
            BackendObservation::Absent => {
                return Err(ApiError::invalid_request(
                    "Gateway backend is not running; start the gateway first",
                ));
            }
        }
    };
    let added = ensure_launch_scopes(&runtime, options).await?;
    Ok(!added.is_empty())
}

/// Serve the launch's explicitly requested agent scopes on the selected
/// runtime: every scope without a live mount is hot-added, and a mount that
/// fails to build fails the request. All-or-nothing: the mounts this loop
/// added are unwound when a later agent fails, so a failed batch ensure
/// leaves no runtime-owned path whose exposure would keep failing later
/// activations of the same clients. A ready answer must mean the requested
/// paths serve — a reused backend can be missing a scope whose mount was
/// reclaimed (same-named client deactivated), and a fresh backend build
/// skips scope mounts that fail; both would otherwise answer ready over a
/// 404 path. Ledger-driven rebuilds of wired clients stay reconcile's
/// business, not a launch failure. Returns the agent ids this call mounted
/// (empty when everything was already covered).
async fn ensure_launch_scopes(
    runtime: &Arc<crate::commands::gateway_cmd::GatewayRuntime>,
    options: &GatewayOptions,
) -> Result<Vec<String>, ApiError> {
    // The generic mount's scope is fixed for the launch: a running proxy
    // cannot swap it. Dedicated agent mounts below are hot-addable.
    if runtime.generic_scope() != &options.scope {
        return Err(ApiError::invalid_request(
            "Gateway is running with a different generic scope; stop it and start again",
        ));
    }
    let mut added: Vec<String> = Vec::new();
    for agent_id in &options.agent_scopes {
        let scope = ScopeRef::Agent {
            agent_id: agent_id.clone(),
        };
        if runtime.covers(&scope) {
            continue;
        }
        // The error's scope must end before the unwind awaits: BoxErr is not
        // Send and its destructor obligation would keep it in the handler
        // future's state across them.
        let failure = if let Err(error) = runtime.ensure_scope(&scope).await {
            Some(format!("Failed to mount agent {agent_id}: {error}"))
        } else {
            None
        };
        if let Some(message) = failure {
            // Only this loop's additions are unwound — the covered paths
            // predate the launch and are not its residue.
            for mounted in added.iter().rev() {
                runtime.unwind_scope(mounted).await;
            }
            return Err(ApiError::internal(message));
        }
        added.push(agent_id.clone());
    }
    Ok(added)
}

/// Ensure a gateway serving `scope` is up and ready: start one when none
/// runs, hot-add the scope's mount when a running gateway lacks it. Shared
/// by /gateway/ensure and the mcpfs management actions.
pub(super) async fn ensure_scope_gateway(
    state: &Arc<ApiState>,
    scope: &ScopeRef,
) -> Result<(), ApiError> {
    let _launch = state.gateway_launch.lock().await;
    ensure_scope_gateway_locked(state, scope).await
}

/// ensure_scope_gateway with the launch lock already held.
async fn ensure_scope_gateway_locked(
    state: &Arc<ApiState>,
    scope: &ScopeRef,
) -> Result<(), ApiError> {
    // The generic mount stays store (fixed for a launch); an agent scope
    // becomes a dedicated /mcp/<agent_id> mount that can hot-add.
    let mut options = GatewayOptions::default();
    if let ScopeRef::Agent { agent_id } = scope {
        options.agent_scopes.push(agent_id.clone());
    }
    options.host = gateway_host(state)?;
    options.port = gateway_port(state)?;
    let already = {
        let mut process = state
            .gateway
            .lock()
            .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?;
        process
            .as_mut()
            .is_some_and(|existing| existing.child.try_wait().is_ok_and(|s| s.is_none()))
    };
    if already {
        let (mut running, _, _summary, _boot) = gateway_status_inner(state)?;
        if !running {
            // Starting right now: wait for readiness, then hot-add.
            wait_for_ready_gateway(state).await?;
            // Re-read after the wait: the pre-wait snapshot said starting,
            // and deciding from the stale value would skip the hot-add and
            // fall into a second start that replaces the child that just
            // became ready.
            running = gateway_status_inner(state)?.0;
        }
        // The generic mount must be store: mcpfs surfaces always read through
        // it or through dedicated agent mounts added by the ensure below.
        if running {
            hot_ensure_scopes(state, &options).await?;
            if let Some(existing) = state
                .gateway
                .lock()
                .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
                .as_mut()
            {
                existing.summary = gateway_summary(&options);
            }
            return Ok(());
        }
    }
    start_gateway_locked(state, &options).await?;
    wait_for_ready_gateway(state).await?;
    Ok(())
}

/// The configured gateway bind host, without touching launch identity.
fn gateway_host(state: &ApiState) -> Result<String, ApiError> {
    let config = state
        .store
        .config_manager()
        .load_app_config_or_default()
        .map_err(|error| {
            ApiError::invalid_request(format!("Failed to load app configuration: {error}"))
        })?;
    Ok(config.gateway.host.clone())
}

/// The configured gateway port, without touching launch identity.
fn gateway_port(state: &ApiState) -> Result<u16, ApiError> {
    let config = state
        .store
        .config_manager()
        .load_app_config_or_default()
        .map_err(|error| {
            ApiError::invalid_request(format!("Failed to load app configuration: {error}"))
        })?;
    Ok(config.gateway.port)
}

/// POST /gateway/ensure — like /gateway/start, but resolves into a ready
/// gateway serving `scope` before answering: start when none runs, hot-add
/// the scope's mount when a running gateway lacks it.
pub(super) async fn gateway_ensure(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<GatewayLaunchQuery>,
) -> ApiResult {
    let _launch = state.gateway_launch.lock().await;
    let mut options = gateway_options(&state, &query)?;
    // ensure targets one scope: the generic mount stays store (fixed for the
    // launch), the requested agent joins the dedicated mounts.
    match query.scope.as_deref().unwrap_or("store") {
        "store" => options.agent_scopes.clear(),
        "agent" => {
            options.scope = ScopeRef::Store;
            let agent_id = query
                .agent_id
                .clone()
                .ok_or_else(|| ApiError::missing_parameter("agent_id"))?;
            if !options.agent_scopes.iter().any(|id| id == &agent_id) {
                options.agent_scopes.push(agent_id);
            }
        }
        _ => {}
    }

    // Already up: satisfy the scope against the running backend.
    let already = {
        let mut process = state
            .gateway
            .lock()
            .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?;
        process.as_mut().is_some_and(|existing| {
            existing.child.try_wait().is_ok_and(|status| status.is_none())
        })
    };
    if already {
        let boot = current_gateway_boot(&state)?;
        let running = boot
            .as_ref()
            .is_some_and(|boot| boot.phase == GatewayBootPhase::Ready);
        if running {
            let changed = hot_ensure_scopes(&state, &options).await?;
            if changed {
                if let Some(existing) = state
                    .gateway
                    .lock()
                    .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
                    .as_mut()
                {
                    existing.summary = gateway_summary(&options);
                }
            }
            let payload = state
                .gateway
                .lock()
                .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
                .as_ref()
                .map(|existing| gateway_payload(existing, true, boot))
                .unwrap_or_else(|| json!({ "running": true }));
            return Ok(success("Gateway is ready", payload));
        }
        // Still starting: fall through to the idempotent-start path, which
        // reports the boot in progress.
        let process = state
            .gateway
            .lock()
            .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?;
        if let Some(existing) = process.as_ref() {
            let boot = current_gateway_boot(&state)?;
            return Ok(success(
                "Gateway is starting",
                gateway_payload(existing, false, boot),
            ));
        }
    }

    // Cold start: reuse the start machinery, then wait for readiness instead
    // of answering early.
    start_gateway_locked(&state, &options).await?;
    wait_for_ready_gateway(&state).await?;
    let boot = current_gateway_boot(&state)?;
    let payload = state
        .gateway
        .lock()
        .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
        .as_ref()
        .map(|existing| gateway_payload(existing, true, boot))
        .unwrap_or_else(|| json!({ "running": true }));
    Ok(success("Gateway is ready", payload))
}

/// The spawn half of /gateway/start, callable while the launch lock is held.
async fn start_gateway_locked(state: &ApiState, options: &GatewayOptions) -> Result<(), ApiError> {
    // Resolve a previous launch's terminal child BEFORE selecting this
    // launch's backend. Every cold start funnels through here; without this
    // reap a retry that races the old watcher (child already exited, not yet
    // reaped) would register its candidate on top of the dead launch's
    // pending state and overwrite the displaced backend — the last ready
    // backend would be lost for good. The reap restores the displaced
    // runtime, so this launch's register displaces the real previous backend.
    let _ = gateway_status_inner(state)?;
    let exe = std::env::current_exe().map_err(|error| {
        ApiError::internal(format!("Failed to locate the mcpstore executable: {error}"))
    })?;
    let upstream_url = match gateway_upstream_url(state) {
        Ok(url) => url,
        Err(error) => {
            let _ = set_gateway_boot(state, GatewayBoot::failed(error.message().to_string()));
            return Err(error);
        }
    };
    let (runtime, reused) = match ensure_gateway_backend(state, options).await {
        Ok(pair) => pair,
        Err(error) => {
            let _ = set_gateway_boot(state, GatewayBoot::failed(error.message().to_string()));
            return Err(error);
        }
    };
    // The launch promised its agent scopes: verify each on the selected
    // runtime before the proxy serves. A reused backend can be missing a
    // scope whose mount was reclaimed, and a fresh backend build skips scope
    // mounts that fail — both must surface as a real error, not a ready
    // answer over a 404 path.
    let added = ensure_launch_scopes(&runtime, options).await.map_err(|error| {
        let _ = set_gateway_boot(state, GatewayBoot::failed(error.message().to_string()));
        error
    })?;
    // The launch verified: share the backend with later requests. The child
    // reaches the runtime only through the slot, so the candidate must be
    // published before the proxy binds — and whatever it displaced is kept
    // in the slot until the launch proves itself, so a never-ready launch
    // can hand the previous backend back. Mounts added to a reused runtime
    // ride the slot too: a non-ready terminal unwinds exactly them, and a
    // ready commit keeps them.
    let generation = state
        .gateway_backend
        .lock()
        .map_err(|_| ApiError::internal("Gateway backend unavailable"))?
        .register(Arc::clone(&runtime), if reused { added } else { Vec::new() });
    // The readiness probe must attribute a 2xx to THIS child: the launch
    // token rides the environment into the proxy, whose /gateway/launch
    // route echoes it. A port squatter answering 200 must never commit.
    let launch_token = super::random_gateway_token();
    set_gateway_boot(state, GatewayBoot::new(GatewayBootPhase::Spawning))?;
    let mut command = tokio::process::Command::new(exe);
    command
        .arg("gateway")
        .args(["--host", &options.host])
        .args(["--port", &options.port.to_string()])
        .args(["--path", &options.path])
        .args(["--upstream-url", &upstream_url])
        .env("MCPSTORE_GATEWAY_TOKEN", state.gateway_token.as_str())
        .env("MCPSTORE_GATEWAY_LAUNCH_TOKEN", &launch_token);
    let mut child = match command.stderr(Stdio::piped()).kill_on_drop(true).spawn() {
        Ok(child) => child,
        Err(error) => {
            // No child exists: the candidate can never become ready, so the
            // slot goes back to what this launch displaced — and mounts the
            // launch added to a reused runtime are unwound from it. The task
            // owns the unwind end to end: this failing request does not
            // wait on it — the next backend reader settles via the slot's
            // in-flight signal.
            let restored = state
                .gateway_backend
                .lock()
                .ok()
                .and_then(|mut slot| slot.restore(generation));
            if let Some((restored, added, signal)) = restored {
                tokio::spawn(unwind_launch_added_task(
                    Arc::clone(&state.gateway_backend),
                    restored,
                    added,
                    signal,
                ));
            }
            let api_error = ApiError::invalid_request(format!(
                "Failed to start gateway child process: {error}"
            ));
            let _ = set_gateway_boot(state, GatewayBoot::failed(api_error.message().to_string()));
            return Err(api_error);
        }
    };
    let pid = child.id().unwrap_or_default();
    let stderr = child.stderr.take();
    let probe_host = match options.host.as_str() {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        value => value,
    };
    let calls_url = format!("http://{probe_host}:{}/calls", options.port);
    let projection_url = format!("http://{probe_host}:{}/projection", options.port);
    state
        .gateway
        .lock()
        .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
        .replace(GatewayProcess {
            pid,
            generation,
            calls_url,
            projection_url,
            descriptor: options.launch_descriptor(),
            summary: gateway_summary(options),
            child,
        });
    if let Some(stderr) = stderr {
        spawn_gateway_stderr_reader(Arc::new(state.clone()), pid, generation, stderr);
    }
    tokio::spawn(wait_for_gateway_ready(
        Arc::new(state.clone()),
        pid,
        generation,
        launch_token,
        options.host.clone(),
        options.port,
    ));
    Ok(())
}

/// Unwind the mounts a failed launch hot-added to a reused runtime, newest
/// first. Best-effort: the launch has already failed, and each unwind step
/// logs its own failures loudly.
async fn unwind_launch_added(
    runtime: &Arc<crate::commands::gateway_cmd::GatewayRuntime>,
    added: &[String],
) {
    for agent_id in added.iter().rev() {
        runtime.unwind_scope(agent_id).await;
    }
}

/// The failed launch's mount unwind, owned by an independent task. The
/// caller hands over the restored runtime, the additions and the signal in
/// one await-free section; the task unwinds and the settlement drop completes
/// the signal and clears the slot's record — on the success path, on an early
/// return, and on a panic's unwind alike, so waiters never wait forever. A
/// partial unwind (a panic mid-task) leaves at most caller-less residue the
/// next reconcile tick prunes from the ledger.
async fn unwind_launch_added_task(
    slot: Arc<std::sync::Mutex<super::GatewayBackendSlot>>,
    runtime: Arc<crate::commands::gateway_cmd::GatewayRuntime>,
    added: Vec<String>,
    signal: Arc<super::UnwindSignal>,
) {
    struct UnwindSettlement {
        slot: Arc<std::sync::Mutex<super::GatewayBackendSlot>>,
        signal: Arc<super::UnwindSignal>,
    }
    impl Drop for UnwindSettlement {
        fn drop(&mut self) {
            self.signal.complete();
            if let Ok(mut slot) = self.slot.lock() {
                slot.finish_unwind(&self.signal);
            }
        }
    }
    let _settlement = UnwindSettlement { slot, signal };
    unwind_launch_added(&runtime, &added).await;
}

/// Readers of the restored backend must not trust its mount table while a
/// failed reuse-launch's unwind is deleting from it: a mount about to vanish
/// must not be adopted as covered, and a lifecycle change must not verify
/// against it. The signal clone happens under the slot lock; the wait runs
/// outside it.
async fn wait_backend_unwind_settled(state: &ApiState) {
    loop {
        let signal = state
            .gateway_backend
            .lock()
            .ok()
            .and_then(|slot| slot.in_flight_unwind());
        let Some(signal) = signal else {
            return;
        };
        signal.wait().await;
        // The spawned unwind only completes the flag; the waiter drops the
        // settled record so the next read sees a settled backend. A newer
        // unwind (a different signal) survives the pointer check and the
        // loop waits on it.
        if let Ok(mut slot) = state.gateway_backend.lock() {
            slot.finish_unwind(&signal);
        }
    }
}

/// Poll the boot state until the current gateway is ready, failed, or gone.
async fn wait_for_ready_gateway(state: &ApiState) -> Result<(), ApiError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let (running, _, _, boot) = gateway_status_inner(state)?;
        if running {
            return Ok(());
        }
        let starting = boot.as_ref().is_some_and(|boot| boot.phase.is_starting());
        if !starting {
            // The boot turned terminal (the child's own stderr can report a
            // bind failure while the process is still dying): reap once on
            // the way out, so this ensure's failure leaves the slot resolved
            // instead of holding the dead launch's candidate for the next
            // caller to trip over.
            let _ = gateway_status_inner(state);
            let reason = boot
                .and_then(|boot| boot.error)
                .unwrap_or_else(|| "gateway exited during startup".to_string());
            return Err(ApiError::invalid_request(format!(
                "Gateway did not become ready: {reason}"
            )));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(ApiError::invalid_request(
                "Gateway did not become ready within 30 seconds",
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The child reaches only this daemon's authenticated internal MCP face.
fn gateway_upstream_url(state: &ApiState) -> Result<String, ApiError> {
    let config = state
        .store
        .config_manager()
        .load_app_config_or_default()
        .map_err(|error| {
            ApiError::invalid_request(format!("Failed to load app configuration: {error}"))
        })?;
    if !config.server.core_enabled {
        return Err(ApiError::invalid_request(
            "The daemon core HTTP face is disabled; enable it before starting the gateway",
        ));
    }
    let mut bind = crate::daemon::listeners::resolve_bind(&config.server.host, config.server.port)
        .map_err(ApiError::from_store)?;
    if bind.ip().is_unspecified() {
        bind.set_ip(if bind.is_ipv4() {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        } else {
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        });
    }
    Ok(format!("http://{bind}"))
}

/// Authenticated, unprefixed MCP backend nested below /internal/gateway.
pub(super) fn gateway_internal_router(state: Arc<ApiState>) -> axum::Router {
    axum::Router::new().nest(
        "/internal/gateway",
        axum::Router::new()
            .fallback(axum::routing::any(gateway_internal))
            .with_state(Arc::clone(&state))
            .layer(axum::middleware::from_fn_with_state(
                state,
                authorize_gateway_internal,
            )),
    )
}

async fn authorize_gateway_internal(
    State(state): State<Arc<ApiState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use subtle::ConstantTimeEq;
    let expected = state.gateway_token.as_bytes();
    let provided = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default()
        .as_bytes();
    if provided.len() != expected.len() || !bool::from(provided.ct_eq(expected)) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}

async fn gateway_internal(
    State(state): State<Arc<ApiState>>,
    request: axum::extract::Request,
) -> Response {
    // Taking the runtime IS the adjudication: a single slot acquisition
    // hands back either the runtime or the signal of an unwind still
    // deleting from it — never a half-unwound table. A signal waits outside
    // the lock and re-enters.
    loop {
        let observation = state
            .gateway_backend
            .lock()
            .ok()
            .map(|slot| slot.observe());
        match observation {
            Some(BackendObservation::Ready(runtime)) => return runtime.handle(request).await,
            Some(BackendObservation::Unwinding(signal)) => {
                signal.wait().await;
                if let Ok(mut slot) = state.gateway_backend.lock() {
                    slot.finish_unwind(&signal);
                }
            }
            Some(BackendObservation::Absent) | None => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "gateway backend is not running; start it through the daemon",
                )
                    .into_response();
            }
        }
    }
}

fn gateway_options(
    state: &ApiState,
    query: &GatewayLaunchQuery,
) -> Result<GatewayOptions, ApiError> {
    let app_config = state
        .store
        .config_manager()
        .load_app_config_or_default()
        .map_err(|error| {
            ApiError::invalid_request(format!("Failed to load app configuration: {error}"))
        })?;
    let scope = match query.scope.as_deref().unwrap_or("store") {
        "store" => ScopeRef::Store,
        "agent" => ScopeRef::Agent {
            agent_id: query
                .agent_id
                .clone()
                .ok_or_else(|| ApiError::missing_parameter("agent_id"))?,
        },
        value => {
            return Err(ApiError::invalid_parameter(
                format!("Unsupported scope: {value}"),
                Some("scope"),
            ))
        }
    };
    // Optional extra dedicated mounts: comma-separated agent ids served at
    // /mcp/<agent_id> alongside the generic mount.
    let mut agent_scopes = Vec::new();
    for entry in query.agent_scopes.iter().flat_map(|s| s.split(',')) {
        let agent_id = entry.trim();
        if agent_id.is_empty() {
            continue;
        }
        if agent_id == "store" {
            return Err(ApiError::invalid_parameter(
                "store is the generic mount; name only agent ids in agent_scopes",
                Some("agent_scopes"),
            ));
        }
        if !agent_scopes.iter().any(|id: &String| id == agent_id) {
            agent_scopes.push(agent_id.to_string());
        }
    }
    let path = crate::gateway::normalize_http_path(query.path.as_deref().unwrap_or("/mcp"));
    if path.starts_with("/mcp/") {
        return Err(ApiError::invalid_parameter(
            "/mcp/<client> is reserved for activated clients",
            Some("path"),
        ));
    }
    Ok(GatewayOptions {
        scope,
        agent_scopes,
        instance_id: query.instance_id,
        session_key: query.session_key.clone(),
        host: query.host.clone().unwrap_or_else(|| "127.0.0.1".into()),
        port: query.port.unwrap_or(app_config.gateway.port),
        path,
        expose_session_state_tools: query.expose_session_state.unwrap_or(false),
        expose_tool_route_tools: query.expose_tool.unwrap_or(false),
        expose_prompt_route_tools: query.expose_prompt.unwrap_or(false),
        expose_resource_route_tools: query.expose_resource.unwrap_or(false),
        expose_openapi_tools: query.expose_openapi.unwrap_or(false),
        expose_service_tools: query.expose_service.unwrap_or(false),
        expose_kv_tools: query.expose_kv.unwrap_or(false),
        expose_search_tools: query.expose_search.unwrap_or(false),
    })
}

/// Running-config snapshot (scope + expose families) carried by GatewayProcess.
fn gateway_summary(options: &GatewayOptions) -> Value {
    let scope = match &options.scope {
        ScopeRef::Store => "store".to_string(),
        ScopeRef::Agent { agent_id } => format!("agent:{agent_id}"),
    };
    json!({
        "scope": scope,
        "agent_scopes": options.agent_scopes,
        "expose": {
            "session_state": options.expose_session_state_tools,
            "tool": options.expose_tool_route_tools,
            "prompt": options.expose_prompt_route_tools,
            "resource": options.expose_resource_route_tools,
            "openapi": options.expose_openapi_tools,
            "service": options.expose_service_tools,
            "kv": options.expose_kv_tools,
            "search": options.expose_search_tools,
        },
    })
}

fn set_gateway_boot(state: &ApiState, boot: GatewayBoot) -> Result<(), ApiError> {
    *state
        .gateway_boot
        .lock()
        .map_err(|_| ApiError::invalid_request("Gateway boot status unavailable"))? = Some(boot);
    Ok(())
}

fn clear_gateway_boot(state: &ApiState) -> Result<(), ApiError> {
    *state
        .gateway_boot
        .lock()
        .map_err(|_| ApiError::invalid_request("Gateway boot status unavailable"))? = None;
    Ok(())
}

fn current_gateway_boot(state: &ApiState) -> Result<Option<GatewayBoot>, ApiError> {
    state
        .gateway_boot
        .lock()
        .map(|boot| boot.clone())
        .map_err(|_| ApiError::invalid_request("Gateway boot status unavailable"))
}

/// Apply a child update only to the launch that produced it. A stopped or
/// replaced child must never overwrite the next launch's progress. The
/// generation is validated in the same lock that writes: a system that
/// recycles the same PID cannot let a stale observer rewrite the current
/// launch's boot. Returns whether the update was applied — a commit may
/// only ride an accepted update, never a rejected one.
fn update_gateway_boot(state: &ApiState, pid: u32, generation: u64, boot: GatewayBoot) -> bool {
    let Ok(gateway) = state.gateway.lock() else {
        return false;
    };
    if !gateway
        .as_ref()
        .is_some_and(|process| process.pid == pid && process.generation == generation)
    {
        return false;
    }
    if let Ok(mut current) = state.gateway_boot.lock() {
        let terminal = current.as_ref().map(|current| current.phase);
        if (terminal == Some(GatewayBootPhase::Failed) && boot.phase != GatewayBootPhase::Failed)
            || (terminal == Some(GatewayBootPhase::Ready) && boot.phase.is_starting())
        {
            return false;
        }
        *current = Some(boot);
        return true;
    }
    false
}

/// Mark a launch failed and take its child for an async kill outside the locks.
fn fail_gateway(
    state: &ApiState,
    pid: u32,
    generation: u64,
    error: String,
) -> Option<GatewayProcess> {
    let mut gateway = state.gateway.lock().ok()?;
    // The final write-back validates the observer INSIDE the lock: a same-PID
    // process recycled into a newer generation must not be taken, have its
    // boot overwritten, or spend the slot's restore on a stale verdict.
    if !gateway
        .as_ref()
        .is_some_and(|process| process.pid == pid && process.generation == generation)
    {
        return None;
    }
    // A launch that never became ready must not keep the slot: its candidate
    // goes back to whatever the launch displaced, and mounts it added to a
    // reused runtime are unwound (off-lock, the launch has already failed).
    // A terminal observed after readiness (the child died once ready) belongs
    // to a committed launch — its backend stays. The generation guard keeps
    // a stale watcher from restoring over a newer launch's registration, and
    // consume-once keeps a second observer of the same failed launch from
    // clearing the restored runtime.
    let committed = state
        .gateway_boot
        .lock()
        .ok()
        .and_then(|boot| boot.as_ref().map(|boot| boot.phase))
        .is_some_and(|phase| phase == GatewayBootPhase::Ready);
    if !committed {
        if let Ok(mut slot) = state.gateway_backend.lock() {
            if let Some((restored, added, signal)) = slot.restore(generation) {
                let restored = Arc::clone(&restored);
                tokio::spawn(unwind_launch_added_task(
                    Arc::clone(&state.gateway_backend),
                    restored,
                    added,
                    signal,
                ));
            }
        }
    }
    if let Ok(mut current) = state.gateway_boot.lock() {
        if current
            .as_ref()
            .is_none_or(|boot| boot.phase != GatewayBootPhase::Failed)
        {
            *current = Some(GatewayBoot::failed(error));
        }
    }
    gateway.take()
}

fn parse_gateway_boot_line(line: &str) -> Option<Result<GatewayBoot, serde_json::Error>> {
    let payload = line.strip_prefix(GATEWAY_BOOT_PREFIX)?.trim_start();
    Some(serde_json::from_str(payload))
}

fn spawn_gateway_stderr_reader(
    state: Arc<ApiState>,
    pid: u32,
    generation: u64,
    stderr: tokio::process::ChildStderr,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => match parse_gateway_boot_line(&line) {
                    Some(Ok(boot)) => {
                        // The child's own Ready report proves it bound its
                        // listener (it comes over our stderr pipe, not the
                        // probed port): commit the launch on it too, so the
                        // displaced backend retires even when the watcher's
                        // next probe has not fired yet.
                        let ready = boot.phase == GatewayBootPhase::Ready;
                        let applied = update_gateway_boot(&state, pid, generation, boot);
                        if ready && applied {
                            if let Ok(mut slot) = state.gateway_backend.lock() {
                                slot.commit(generation);
                            }
                        }
                    }
                    Some(Err(error)) => {
                        crate::commands::gateway_cmd::gateway_log(&format!(
                            "[GATEWAY] invalid boot progress from pid {pid}: {error}"
                        ))
                    }
                    None => crate::commands::gateway_cmd::gateway_log(&line),
                },
                Ok(None) => break,
                Err(error) => {
                    crate::commands::gateway_cmd::gateway_log(&format!(
                        "[GATEWAY] failed to read child stderr from pid {pid}: {error}"
                    ));
                    break;
                }
            }
        }
    });
}

async fn wait_for_gateway_ready(
    state: Arc<ApiState>,
    pid: u32,
    generation: u64,
    launch_token: String,
    host: String,
    port: u16,
) {
    let probe_host = match host.as_str() {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        value => value,
    };
    let health_url = format!("http://{probe_host}:{port}/health");
    // The proxy binds before this check. The child appends THIS launch's
    // secret to its proxied /health answer, so one response proves both
    // facts: the authenticated daemon backend is reachable AND the answer
    // comes from this child — a port squatter replying 2xx on the probed
    // port cannot satisfy it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);

    loop {
        let terminal_error = {
            let Ok(mut gateway) = state.gateway.lock() else {
                return;
            };
            let Some(process) = gateway
                .as_mut()
                .filter(|process| process.pid == pid && process.generation == generation)
            else {
                return;
            };
            match process.child.try_wait() {
                Ok(None) => {
                    if state
                        .gateway_boot
                        .lock()
                        .ok()
                        .and_then(|boot| {
                            boot.as_ref()
                                .map(|boot| boot.phase == GatewayBootPhase::Ready)
                        })
                        .unwrap_or(false)
                    {
                        // Ready was reported over the child's stderr (its
                        // bind proof): retire whatever this launch displaced.
                        if let Ok(mut slot) = state.gateway_backend.lock() {
                            slot.commit(generation);
                        }
                        return;
                    }
                    None
                }
                Ok(Some(status)) => Some(format!("Gateway process exited with status {status}")),
                Err(error) => Some(format!("Failed to inspect gateway child process: {error}")),
            }
        };
        if let Some(error) = terminal_error {
            fail_gateway(&state, pid, generation, error);
            return;
        }

        let ready = tokio::time::timeout(
            Duration::from_millis(500),
            async {
                let response = state.http_client.get(&health_url).send().await.ok()?;
                if !response.status().is_success() {
                    return None;
                }
                let body: serde_json::Value = response.json().await.ok()?;
                (body["launch"].as_str() == Some(launch_token.as_str())).then_some(())
            },
        )
        .await
        .ok()
        .flatten()
        .is_some();
        if ready {
            // Commit only rides an accepted boot update: a stale or replaced
            // process must not retire the displaced backend.
            if update_gateway_boot(
                &state,
                pid,
                generation,
                GatewayBoot::new(GatewayBootPhase::Ready),
            ) {
                if let Ok(mut slot) = state.gateway_backend.lock() {
                    slot.commit(generation);
                }
            }
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            let process = fail_gateway(
                &state,
                pid,
                generation,
                format!("Timed out waiting for daemon-backed gateway health at {health_url}"),
            );
            if let Some(mut process) = process {
                let _ = process.child.kill().await;
                let _ = process.child.wait().await;
            }
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[allow(clippy::type_complexity)]
fn gateway_status_inner(
    state: &ApiState,
) -> Result<(bool, Option<u32>, Option<Value>, Option<GatewayBoot>), ApiError> {
    let mut gateway = state
        .gateway
        .lock()
        .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?;
    let mut boot = state
        .gateway_boot
        .lock()
        .map_err(|_| ApiError::invalid_request("Gateway boot status unavailable"))?;

    let terminal = if let Some(process) = gateway.as_mut() {
        match process.child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) => Some((process.generation, format!("Gateway process exited with status {status}"))),
            Err(error) => Some((
                process.generation,
                format!("Failed to inspect gateway child process: {error}"),
            )),
        }
    } else {
        None
    };
    if let Some((generation, error)) = terminal {
        // A launch that never became ready must not keep the slot: its
        // candidate goes back to whatever it displaced, and mounts it added
        // to a reused runtime are unwound off-lock (the launch is already
        // dead). A child that died after readiness belongs to a committed
        // launch — its backend stays.
        let committed = boot
            .as_ref()
            .is_some_and(|boot| boot.phase == GatewayBootPhase::Ready);
        if !committed {
            if let Ok(mut slot) = state.gateway_backend.lock() {
                if let Some((restored, added, signal)) = slot.restore(generation) {
                    let restored = Arc::clone(&restored);
                    tokio::spawn(unwind_launch_added_task(
                        Arc::clone(&state.gateway_backend),
                        restored,
                        added,
                        signal,
                    ));
                }
            }
        }
        if boot
            .as_ref()
            .is_none_or(|boot| boot.phase != GatewayBootPhase::Failed)
        {
            *boot = Some(GatewayBoot::failed(error));
        }
        *gateway = None;
    }

    let (pid, summary) = gateway
        .as_ref()
        .map(|process| (Some(process.pid), Some(process.summary.clone())))
        .unwrap_or((None, None));
    let running = pid.is_some()
        && boot
            .as_ref()
            .is_some_and(|boot| boot.phase == GatewayBootPhase::Ready);
    Ok((running, pid, summary, boot.clone()))
}

fn gateway_payload(process: &GatewayProcess, running: bool, boot: Option<GatewayBoot>) -> Value {
    let starting = boot.as_ref().is_some_and(|boot| boot.phase.is_starting());
    json!({
        "running": running,
        "starting": starting,
        "pid": process.pid,
        "url": process.descriptor.url,
        "summary": process.summary,
        "boot": boot,
    })
}

#[derive(Deserialize, Default)]
pub(super) struct GatewayRequestsQuery {
    after: Option<u64>,
    wait_ms: Option<u64>,
}

pub(super) async fn gateway_requests(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<GatewayRequestsQuery>,
) -> ApiResult {
    let (running, _, _, _) = gateway_status_inner(&state)?;
    let calls_url = if running {
        state
            .gateway
            .lock()
            .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
            .as_ref()
            .map(|process| process.calls_url.clone())
    } else {
        None
    };
    let Some(calls_url) = calls_url else {
        // The gateway child owns the live in-memory log, but its terminal
        // snapshots survive in the telemetry DB. Serve those so the panel
        // keeps showing the last known calls instead of an empty history.
        // The read is a blocking SQLite query, so it stays off the async worker.
        // Honor the caller's `after` cursor: re-sending the full history on
        // every poll would keep the page non-empty forever, and the panel's
        // idle throttle only engages on empty pages.
        let after = query.after.unwrap_or(0);
        let persisted_state = Arc::clone(&state);
        let persisted = tokio::task::spawn_blocking(move || {
            persisted_gateway_calls(&persisted_state, after)
        })
        .await
        .map_err(|error| {
            ApiError::internal(format!("Gateway call read task failed: {error}"))
        })?;
        let (latest_seq, records) = match persisted {
            Ok(Some((latest_seq, records))) => (latest_seq, records),
            // No DB yet, or an unreadable one: stay on the old empty response
            // rather than failing the whole panel over diagnostics data.
            Ok(None) => (0, Vec::new()),
            Err(error) => {
                tracing::warn!(%error, "persisted gateway calls read failed");
                (0, Vec::new())
            }
        };
        let requests: Vec<Value> = records
            .iter()
            .map(|record| serde_json::to_value(record).unwrap_or(Value::Null))
            .collect();
        return Ok(success(
            "Gateway is not running",
            json!({
                "running": false,
                "requests": requests,
                "latest_seq": latest_seq,
            }),
        ));
    };
    // Read the daemon-owned call log through the proxy, preserving the same
    // `after` + `wait_ms` long-poll semantics.
    let mut url = reqwest::Url::parse(&calls_url)
        .map_err(|error| ApiError::internal(format!("Invalid gateway management URL: {error}")))?;
    url.query_pairs_mut()
        .append_pair("after", &query.after.unwrap_or(0).to_string());
    if let Some(wait_ms) = query.wait_ms {
        url.query_pairs_mut()
            .append_pair("wait_ms", &wait_ms.to_string());
    }
    let response = state
        .http_client
        .get(url)
        .send()
        .await
        .map_err(|_| ApiError::invalid_request("Gateway process has exited"))?;
    let payload: Value = response
        .json()
        .await
        .map_err(|_| ApiError::invalid_request("Failed to parse gateway response"))?;
    Ok(success(
        "Gateway request records fetched successfully",
        payload["data"].clone(),
    ))
}

/// Durable call records for a stopped gateway. `Ok(None)` means the DB has no
/// call log at all, which is distinct from "has one but it is empty".
///
/// The error stays concrete because the result crosses a `spawn_blocking`
/// boundary, which `Box<dyn Error>` would not.
fn persisted_gateway_calls(
    state: &ApiState,
    after: u64,
) -> Result<
    Option<(u64, Vec<crate::gateway::GatewayCallRecord>)>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let config_manager = state.store.config_manager();
    let app_config = config_manager.load_app_config_or_default()?;
    let calls_config = &app_config.diagnostics.gateway_calls;
    if !calls_config.enabled {
        return Ok(None);
    }
    let path = crate::telemetry::db_path(config_manager);
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(
        crate::gateway::GatewayCallLog::load_persisted(&path, calls_config, after)?,
    ))
}

/// GET /gateway/projection — per-mount projection issues (down/skipped/
/// degraded tools) forwarded to the child's /projection route.
pub(super) async fn gateway_projection(State(state): State<Arc<ApiState>>) -> ApiResult {
    let (running, _, _, _) = gateway_status_inner(&state)?;
    let projection_url = if running {
        state
            .gateway
            .lock()
            .map_err(|_| ApiError::invalid_request("Gateway status unavailable"))?
            .as_ref()
            .map(|process| process.projection_url.clone())
    } else {
        None
    };
    let Some(projection_url) = projection_url else {
        return Ok(success(
            "Gateway is not running",
            json!({ "running": false, "mounts": [] }),
        ));
    };
    let response = state
        .http_client
        .get(projection_url)
        .send()
        .await
        .map_err(|_| ApiError::invalid_request("Gateway process has exited"))?;
    let payload: Value = response
        .json()
        .await
        .map_err(|_| ApiError::invalid_request("Failed to parse gateway response"))?;
    Ok(success(
        "Gateway projection fetched successfully",
        payload["data"].clone(),
    ))
}

pub(super) fn wired_state_path<T: PanelCtx>(state: &T) -> std::path::PathBuf {
    state
        .config_manager()
        .app_config_path()
        .with_file_name("gateway-wired.json")
}

/// Entry URL host for wired clients: the address an agent can actually dial
/// the gateway at (generate the entry per where the agent reaches the
/// gateway, not where the gateway happens to bind). A loopback
/// bind serves 127.0.0.1; an all-interfaces bind serves the machine's
/// primary LAN address; an explicit host passes through untouched.
fn gateway_entry_host(gateway_host: &str) -> String {
    match gateway_host {
        "127.0.0.1" | "localhost" | "::1" => "127.0.0.1".to_string(),
        "0.0.0.0" | "::" => primary_lan_address().unwrap_or_else(|| "127.0.0.1".to_string()),
        other => other.to_string(),
    }
}

/// Primary outbound address: UDP connect() only picks the default route in
/// the routing table — no packet is sent (ponytail: first IPv4 route wins;
/// multi-homed hosts with per-agent faces need the P1 phase-2 key work).
fn primary_lan_address() -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

/// The single place wired entry URLs are generated from config.
fn gateway_entry_url(gateway_host: &str, port: u16, client_id: &str) -> String {
    let host = gateway_entry_host(gateway_host);
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}/mcp/{client_id}")
    } else {
        format!("http://{host}:{port}/mcp/{client_id}")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GatewayWireQuery {
    client: String,
}

pub(super) fn default_gateway_url<T: PanelCtx>(
    state: &T,
    client_id: &str,
) -> Result<String, ApiError> {
    let app_config = state
        .config_manager()
        .load_app_config_or_default()
        .map_err(|error| {
            ApiError::invalid_request(format!("Failed to load app configuration: {error}"))
        })?;
    Ok(gateway_entry_url(
        &app_config.gateway.host,
        app_config.gateway.port,
        client_id,
    ))
}

fn mount_payload(entry: &mcpstore::client_wire::WiredEntry, url: String) -> Value {
    json!({"client_id": entry.client_id, "applied_at_unix_ms": entry.applied_at_unix_ms,
        "scope": entry.scope(), "expose": entry.effective_expose(), "url": url})
}

pub(super) async fn gateway_wired<T: PanelCtx>(State(state): State<Arc<T>>) -> ApiResult {
    let wired = mcpstore::client_wire::load_wired_state(&wired_state_path(state.as_ref()))
        .map_err(ApiError::from_store)?;
    let config = state
        .config_manager()
        .load_app_config_or_default()
        .map_err(|error| ApiError::internal(error.to_string()))?;
    let entries = wired
        .entries
        .iter()
        .map(|entry| {
            mount_payload(
                entry,
                gateway_entry_url(&config.gateway.host, config.gateway.port, &entry.client_id),
            )
        })
        .collect();
    Ok(success("Active gateway mounts", Value::Array(entries)))
}

/// Wait until the gateway face is quiescent: no launch is pending (a live
/// child whose boot has not reached Ready) and no restored backend is being
/// unwound. Lifecycle changes call this BEFORE touching the ledger, so a
/// request that times out or is cancelled while waiting leaves the
/// persistent state exactly as it was — the previous order wrote the ledger
/// first and a dropped future skipped the rollback, letting a timed-out
/// activation take effect through the next reconcile.
async fn settle_gateway_lifecycle(state: &ApiState) -> mcpstore::Result<()> {
    // A start accepted but not yet ready keeps its candidate in the slot:
    // /gateway/start answers before the child binds and releases the launch
    // lock, so lifecycle changes can arrive inside that window. Applying one
    // to the candidate would let a failed launch discard a change the caller
    // already saw confirmed (deactivated path answering 200 again after the
    // restart, activated path 404). Wait for the generation's verdict —
    // commit or restore — then reconcile against the backend that will
    // actually serve. Reads stay lock-free; only this mutation waits, and
    // the wait itself reaps a dead child so a failed launch settles here.
    wait_for_launch_verdict(state).await?;
    wait_backend_unwind_settled(state).await;
    Ok(())
}

/// The live backend whose mounts a lifecycle change commits to, if any.
/// The read goes through the slot's adjudicated path: an in-flight unwind
/// yields no runtime, and the ledger-only branch that follows is
/// self-healing (the reconcile tick mounts ledger entries). The commit
/// itself serializes against any unwind through the update lock either way.
fn lifecycle_backend(
    state: &ApiState,
) -> Option<Arc<crate::commands::gateway_cmd::GatewayRuntime>> {
    match state.gateway_backend.lock().ok()?.observe() {
        super::BackendObservation::Ready(runtime) => Some(runtime),
        super::BackendObservation::Unwinding(_) | super::BackendObservation::Absent => None,
    }
}

/// Poll until no launch is pending: a live child whose boot has not reached
/// Ready. A boot record without a live child is stale bookkeeping (a backend
/// built directly, or a launch whose process was already taken) — it settles
/// the wait. A Failed boot with the child still dying also waits: the child
/// has not been reaped yet, so the slot still holds the failed launch's
/// candidate, and applying a lifecycle change to it would lose the change
/// when the next launch's reap restores the displaced backend.
async fn wait_for_launch_verdict(state: &ApiState) -> mcpstore::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(200);
    loop {
        let (_, _, _, boot) = gateway_status_inner(state).map_err(|error| {
            mcpstore::Error::new(mcpstore::FailureCode::Internal, error.message())
        })?;
        let live_child = state
            .gateway
            .lock()
            .ok()
            .is_some_and(|gateway| gateway.is_some());
        let pending = live_child
            && boot
                .as_ref()
                .is_some_and(|boot| boot.phase != GatewayBootPhase::Ready);
        if !pending {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(mcpstore::Error::new(
                mcpstore::FailureCode::Internal,
                "gateway launch did not settle; lifecycle change cannot be confirmed",
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn set_activation(
    state: &ApiState,
    id: &str,
    active: bool,
) -> mcpstore::Result<Value> {
    let _launch = state.gateway_launch.lock().await;
    let ledger = wired_state_path(state);
    let url = default_gateway_url(state, id).map_err(|error| {
        mcpstore::Error::new(mcpstore::FailureCode::ConfigInvalid, error.message())
    })?;
    // Settlement BEFORE any persistent change: a request that times out or
    // is cancelled while the gateway face is unsettled must leave the
    // ledger, mounts and projections exactly as they were.
    if !active {
        let wired = mcpstore::client_wire::load_wired_state(&ledger)?;
        let entry = wired
            .entries
            .iter()
            .find(|entry| entry.client_id == id)
            .cloned()
            .ok_or_else(|| {
                mcpstore::Error::new(
                    mcpstore::FailureCode::InvalidInput,
                    format!("Client {id} is not active"),
                )
            })?;
        settle_gateway_lifecycle(state).await?;
        match lifecycle_backend(state) {
            Some(backend) => {
                // Every cancellable wait (settlement, update lock) ran before
                // this point; the commit itself is synchronous under the
                // reconcile's update lock, so a dropped request can never
                // leave a written ledger with an unpublished mount for the
                // next reconcile to make real.
                backend
                    .commit_mounts(|mounts| {
                        mcpstore::client_wire::unwire_gateway(id, &ledger)?;
                        mounts.remove_client_mount(&format!("/mcp/{id}"), id);
                        mounts.publish();
                        Ok(())
                    })
                    .await?;
            }
            None => {
                // No live backend: the ledger is the whole change, and the
                // next launch builds its mounts from it.
                mcpstore::client_wire::unwire_gateway(id, &ledger)?;
            }
        }
        return Ok(mount_payload(&entry, url));
    }
    if mcpstore::agents::by_id(id).is_none() {
        return Err(mcpstore::Error::new(
            mcpstore::FailureCode::InvalidInput,
            format!("Unknown or disabled client plugin: {id}"),
        ));
    }
    mcpstore::agent_shell::validate_agent_shell_id(id)?;
    // The binding write joins the ledger inside the protected commit below:
    // a request dropped by its deadline — during settlement or while the
    // mount builds — must leave the binding registry untouched too.
    settle_gateway_lifecycle(state).await?;
    let bindings = ledger.with_file_name("client-agents.json");
    match lifecycle_backend(state) {
        Some(backend) => {
            // Snapshot the pre-existing entry: a failure must restore
            // exactly it — never unwire an already-active client and never
            // overwrite its exposure fields with a default wire.
            let wired = mcpstore::client_wire::load_wired_state(&ledger)?;
            let original = wired
                .entries
                .iter()
                .find(|entry| entry.client_id == id)
                .cloned();
            let entry = original.unwrap_or_else(|| mcpstore::client_wire::WiredEntry {
                client_id: id.to_owned(),
                applied_at_unix_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
                expose: None,
            });
            // The cancellable part runs first: the mount build awaits with
            // nothing persisted yet.
            let (path, mount) = backend.build_client_mount(&entry).await?;
            let mut wired_entry = None;
            backend
                .commit_mounts(|mounts| {
                    // The gate runs before any persistence: refusing a
                    // same-surface takeover leaves the ledger, the binding
                    // registry and the mount table exactly as they were.
                    mounts.refuse_same_surface_takeover(&path, &mount)?;
                    let wired = bind_client_entry(&bindings, &ledger, id)?;
                    wired_entry = Some(wired);
                    mounts.insert_mount(path, mount);
                    mounts.publish();
                    Ok(())
                })
                .await?;
            return Ok(mount_payload(
                wired_entry.as_ref().expect("the commit wrote the wired entry"),
                url,
            ));
        }
        None => {
            // No live backend: the ledger is the whole change, and the next
            // launch builds its mounts from it.
            let wired = bind_client_entry(&bindings, &ledger, id)?;
            return Ok(mount_payload(&wired, url));
        }
    }
}

/// The binding registry's pre-commit state: `None` = absent, `Some` = the
/// exact bytes to swap back. Only `NotFound` counts as absent — every other
/// read failure (a permission error above all) returns before a single
/// write, because misreading an unreadable file as "no registry" would let
/// the rollback delete a full registry of unrelated clients.
fn snapshot_binding_registry(bindings: &std::path::Path) -> mcpstore::Result<Option<Vec<u8>>> {
    match std::fs::read(bindings) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(mcpstore::Error::new(
            mcpstore::FailureCode::Internal,
            format!("Failed to read {}: {error}", bindings.display()),
        )),
    }
}

/// Commit the client's binding and ledger entry as one step, shared by both
/// activation branches. An already-correct binding writes nothing — the
/// registry keeps its inode, permissions and bytes, and a ledger failure
/// needs no compensation. A changed binding backs the pre-commit registry
/// up to an independent path BEFORE the overwrite, so a failed ledger save
/// swaps the old bytes back with one atomic rename; a failed swap-back keeps
/// the backup on disk (it holds the only copy of the old registry) and names
/// its location alongside both errors.
///
/// The plan, the backup and the write all derive from ONE snapshot (`pre`,
/// taken under the writer lock), and the commit verifies just before writing
/// that the file still holds exactly it: a writer that bypasses the lock and
/// commits between the snapshot and the write aborts the commit safely
/// instead of planning over their version. Lock-abiding writers cannot land
/// here at all — this function, the public SDK helpers and the registry
/// saves all hold the same registry lock for their whole sequence — so the
/// verification only ever fires against a raw, out-of-protocol writer, and
/// the compensation still refuses a rollback that would overwrite whatever
/// is on disk now.
///
/// An already-correct binding writes nothing — but it still commits a ledger
/// entry against the version it planned from, so the no-write branch runs
/// the same verification before the ledger op: a mismatch refuses the whole
/// commit (nothing written, nothing to compensate) and the activation is
/// retried against the newer version.
fn bind_client_entry(
    bindings: &std::path::Path,
    ledger: &std::path::Path,
    id: &str,
) -> mcpstore::Result<mcpstore::client_wire::WiredEntry> {
    // One writer at a time, for the whole plan-write-commit-compensate
    // sequence, including every compensation step below.
    let _registry_lock = mcpstore::client_agent::lock_client_agent_registry(bindings)?;
    let pre = snapshot_binding_registry(bindings)?;
    let pre_registry: mcpstore::client_agent::ClientAgentRegistry = match &pre {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|error| {
            mcpstore::Error::new(
                mcpstore::FailureCode::Internal,
                format!("Failed to parse {}: {error}", bindings.display()),
            )
        })?,
        None => Default::default(),
    };
    // The plan decides from the snapshot, not from a fresh read. An
    // already-correct binding needs no write — so it also needs no backup and
    // cannot fail on obstructed backup preparation: the ledger op runs
    // against a freshly verified version.
    let mut backup: Option<ClaimedBackup> = None;
    let mut written: Option<Vec<u8>> = None;
    let modified =
        match mcpstore::client_agent::plan_client_agent_binding_from(&pre_registry, id) {
            None => {
                // No registry write is planned, but the ledger entry still
                // records this client against the version it planned from:
                // verify the file still holds exactly that before wiring.
                #[cfg(test)]
                land_raw_writer_version(bindings);
                let current = snapshot_binding_registry(bindings)?;
                if current.as_deref() != pre.as_deref() {
                    return Err(mcpstore::Error::new(
                        mcpstore::FailureCode::ConfigConflict,
                        format!(
                            "the client binding registry for '{id}' changed on disk while the commit was being prepared; the commit was refused before writing anything — retry the activation"
                        ),
                    ));
                }
                false
            }
            Some(agent_id) => {
                backup = backup_binding_registry(bindings, pre.as_deref())?;
                // Commit-time verification: the file must still hold the
                // version this commit planned from. A mismatch means a raw
                // writer landed meanwhile — nothing has been written yet, so
                // discarding this commit's backup leaves their version
                // untouched; the disposition of the discarded backup is part
                // of the error.
                #[cfg(test)]
                land_raw_writer_version(bindings);
                let current = match snapshot_binding_registry(bindings) {
                    Ok(current) => current,
                    Err(error) => return Err(discard_backup(backup, error)),
                };
                if current.as_deref() != pre.as_deref() {
                    return Err(discard_backup(
                        backup,
                        mcpstore::Error::new(
                            mcpstore::FailureCode::ConfigConflict,
                            format!(
                                "the client binding registry for '{id}' changed on disk while the commit was being prepared; the commit was refused before writing anything — retry the activation"
                            ),
                        ),
                    ));
                }
                written = match mcpstore::client_agent::write_client_agent_binding_from(
                    bindings,
                    &pre_registry,
                    id,
                    &agent_id,
                    &_registry_lock,
                ) {
                    Ok(written) => Some(written),
                    Err(error) => return Err(discard_backup(backup, error)),
                };
                true
            }
        };
    #[cfg(test)]
    park_before_save(bindings);
    match mcpstore::client_wire::wire_gateway(id, ledger) {
        Ok(entry) => {
            drop_backup(backup.as_ref());
            Ok(entry)
        }
        // The registry was never touched: the ledger error is returned as is.
        Err(error) if !modified => {
            drop_backup(backup.as_ref());
            Err(error)
        }
        Err(error) => Err(restore_binding_registry(
            bindings,
            backup,
            written.as_deref(),
            error,
        )),
    }
}

/// Copy the pre-commit registry bytes to a per-commit backup — the swap-back
/// source for a failed commit. The backup is created EXCLUSIVELY at its
/// final path: a candidate name that turns out to be occupied — another
/// process's backup, a restart's leftover, a planted file — is never
/// replaced, never deleted; the claim refuses and a fresh name is tried, so
/// every preparation consumes a path it demonstrably owns. The file is
/// created owner-only and the registry's permission bits are then set
/// explicitly on the owned handle, so the swap-back restores the file
/// identity regardless of the process umask (creation modes are umasked;
/// an explicit set on an owned file is not). A failure after the claim
/// removes only the file this attempt created. Independent of the registry's
/// working temp path (`mcpstore-tmp`), so one planted obstruction cannot
/// break both the save and the restore; a preparation failure returns before
/// any commit write happens. `None` (no registry existed) needs no backup:
/// absence is the restore target.
fn backup_binding_registry(
    bindings: &std::path::Path,
    original: Option<&[u8]>,
) -> mcpstore::Result<Option<ClaimedBackup>> {
    let Some(bytes) = original else {
        return Ok(None);
    };
    let mode = original_mode(bindings);
    for _ in 0..8 {
        let backup = unique_backup_path(bindings);
        match claim_backup_file(&backup, bytes, mode) {
            Ok(claim) => return Ok(Some(claim)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(mcpstore::Error::new(
                    mcpstore::FailureCode::Internal,
                    format!("Failed to back up {}: {error}", backup.display()),
                ));
            }
        }
    }
    Err(mcpstore::Error::new(
        mcpstore::FailureCode::Internal,
        format!(
            "Failed to back up {}: every candidate backup name stayed occupied",
            bindings.display()
        ),
    ))
}

/// A backup this commit created by exclusive create and still owns. The
/// still-open handle is the ownership proof carried through the commit's
/// whole lifecycle: the exclusive create proved the path was ours at claim
/// time, and every later operation on the backup (drop on success, discard
/// on refusal, swap-back on compensation, the recovery note) re-verifies the
/// path still refers to THIS file — unix compares inodes through the handle
/// — so a path reassigned to another actor's file after the claim is never
/// deleted, never moved, never installed as the registry. The pre-commit
/// bytes stay in memory: when the backup path is gone, reassigned, or
/// unidentifiable, the commit can still restore the true pre-commit state
/// from here, so no failure path has to describe a file it cannot prove.
/// The result of re-proving a claim's identity at its path.
enum ClaimIdentity {
    /// The path still holds the claim's own inode with the claim's own bytes.
    Ours,
    /// The path holds a different file now.
    Reassigned,
    /// The path still holds the claim's inode, but its bytes were rewritten
    /// in place — the content is somebody else's now.
    RewrittenInPlace,
    /// The path is gone.
    Vanished,
    /// The identity check itself failed; nothing can be proven.
    Unverifiable(std::io::Error),
}

#[derive(Debug)]
struct ClaimedBackup {
    path: std::path::PathBuf,
    file: std::fs::File,
    bytes: Vec<u8>,
    mode: u32,
}

impl ClaimedBackup {
    /// Whether the claimed path still holds THIS claim: its own inode AND
    /// its own bytes. The inode alone is not identity — an in-place rewrite
    /// keeps the inode but loses the pre-commit content — so every decision
    /// that would act on the path re-reads it and compares against the
    /// bytes the claim owns in memory.
    #[cfg(unix)]
    fn claim_identity(&self) -> ClaimIdentity {
        use std::os::unix::fs::MetadataExt;
        let claimed = match self.file.metadata() {
            Ok(meta) => meta.ino(),
            Err(error) => return ClaimIdentity::Unverifiable(error),
        };
        match std::fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.ino() == claimed => {}
            Ok(_) => return ClaimIdentity::Reassigned,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ClaimIdentity::Vanished
            }
            Err(error) => return ClaimIdentity::Unverifiable(error),
        }
        match std::fs::read(&self.path) {
            Ok(bytes) if bytes == self.bytes => ClaimIdentity::Ours,
            Ok(_) => ClaimIdentity::RewrittenInPlace,
            Err(error) => ClaimIdentity::Unverifiable(error),
        }
    }

    /// Off unix there is no inode to compare: presence plus the exact bytes
    /// is the identity (the exclusive claim is the only in-protocol writer
    /// of that path there).
    #[cfg(not(unix))]
    fn claim_identity(&self) -> ClaimIdentity {
        match std::fs::symlink_metadata(&self.path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ClaimIdentity::Vanished
            }
            Err(error) => return ClaimIdentity::Unverifiable(error),
        }
        match std::fs::read(&self.path) {
            Ok(bytes) if bytes == self.bytes => ClaimIdentity::Ours,
            Ok(_) => ClaimIdentity::RewrittenInPlace,
            Err(error) => ClaimIdentity::Unverifiable(error),
        }
    }

    /// Identity-verified removal: the disposition names removed,
    /// rewritten-and-left-alone, reassigned-and-left-alone, already-gone, or
    /// the underlying failure.
    fn remove(&self) -> String {
        remove_claimed_file(&self.file, &self.path, "backup", Some(&self.bytes))
    }

    /// The verified recovery note for an error message. When the claimed
    /// path still holds this claim, the note pins it; otherwise the bytes
    /// are re-materialized at a fresh exclusive name and THAT path is
    /// pinned — the note only ever names a path that really holds the
    /// pre-commit bytes right now.
    fn recovery_note(&self, bindings: &std::path::Path) -> String {
        let restore_hint = |path: &std::path::Path| {
            format!(
                "run `mcpstore config restore-client-registry {}` to install it as the binding registry",
                path.display()
            )
        };
        let why = match self.claim_identity() {
            ClaimIdentity::Ours => {
                return format!(
                    "the pre-commit registry is preserved at {} ({})",
                    self.path.display(),
                    restore_hint(&self.path)
                )
            }
            ClaimIdentity::Reassigned => "was reassigned to another file".to_string(),
            ClaimIdentity::RewrittenInPlace => "was rewritten in place".to_string(),
            ClaimIdentity::Vanished => "is gone".to_string(),
            ClaimIdentity::Unverifiable(error) => format!("could not be identified ({error})"),
        };
        match re_materialize_backup(bindings, self) {
            Ok(fresh) => format!(
                "the pre-commit registry copy at {} {why}; the pre-commit bytes are preserved at {} ({})",
                self.path.display(),
                fresh.path.display(),
                restore_hint(&fresh.path)
            ),
            Err(error) => format!(
                "the pre-commit registry copy at {} {why} and re-materializing the bytes failed: {error}",
                self.path.display()
            ),
        }
    }
}

/// Create the backup at ONE final path with an exclusive create and write
/// the bytes through the claimed handle, returning the claim: the open
/// handle, the exact bytes, and the permission bits stay owned by the caller
/// for every later decision. A failure while the claim itself is open leaves
/// the filesystem untouched; a failure after the claim (the permission set
/// or the write) removes the file this attempt owns — the exclusive create
/// proves nobody else's file can be at that path AT CLAIM TIME, and the
/// removal re-proves it still holds THIS attempt's inode before unlinking:
/// a path that was reassigned to somebody else's file after the claim is
/// left untouched and reported. The error carries the cleanup disposition —
/// removed, or exactly why it was not.
fn claim_backup_file(
    backup: &std::path::Path,
    bytes: &[u8],
    mode: u32,
) -> std::io::Result<ClaimedBackup> {
    let claimed = claim_backup_file_with_writer(backup, |file| {
        use std::io::Write;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        file.write_all(bytes)
    }, |file| remove_claimed_file(file, backup, "backup", None))?;
    Ok(ClaimedBackup {
        path: backup.to_path_buf(),
        file: claimed,
        bytes: bytes.to_vec(),
        mode,
    })
}

/// The claim machinery with the post-claim work and the cleanup injectable:
/// production passes the real permission-set + write and the standard
/// ownership-verified removal; the cleanup-ownership regressions pass a
/// failing writer to reach the removal path deterministically. The claimed
/// handle STAYS OPEN on success — it is the identity the rest of the commit
/// verifies against.
fn claim_backup_file_with_writer(
    backup: &std::path::Path,
    post_claim: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    cleanup: impl FnOnce(&std::fs::File) -> String,
) -> std::io::Result<std::fs::File> {
    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Start at owner-only: no wider permissions exist even for the
            // instant before the original bits are set below.
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(backup)?
        }
        #[cfg(not(unix))]
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(backup)?
    };
    if let Err(error) = post_claim(&mut file) {
        let disposition = cleanup(&file);
        return Err(std::io::Error::other(format!(
            "{error}; cleanup of this attempt's claim: {disposition}"
        )));
    }
    Ok(file)
}

/// Remove a file this attempt claimed exclusively — but only if the path
/// STILL refers to the file this attempt owns, with the expected bytes when
/// the caller knows them. The claim's exclusive create made the path ours at
/// claim time; by cleanup time an external actor may have replaced it (their
/// file must never be unlinked by this attempt's error path) or rewritten it
/// in place (same inode, different bytes — not ours to consume). Unix
/// compares inodes through the still-open handle and the content gate
/// re-reads the bytes; other platforms fall back to presence plus bytes (the
/// exclusive claim is the only in-protocol writer of that path there). The
/// returned text is the cleanup disposition for the caller's error: removed,
/// reassigned-and-skipped, rewritten-and-skipped, already-gone, or failed
/// with the underlying error. `noun` names the file in the disposition
/// ("backup", "moved-aside registry", ...) so every message says what it
/// actually acted on.
/// The content gate for an identity-verified removal: when the caller knows
/// the bytes the file must hold, a same-inode rewrite is NOT identity — the
/// file refuses to be removed and says so. `None` (no known content) keeps
/// the inode/presence proof alone. Returns the refusal text when the removal
/// must not proceed.
fn content_rewrite_refusal(
    claimed_path: &std::path::Path,
    noun: &str,
    expected: Option<&[u8]>,
) -> Option<String> {
    let expected = expected?;
    match std::fs::read(claimed_path) {
        Ok(bytes) if bytes != expected => Some(format!(
            "the claimed {noun} at {} still holds its inode but its bytes were rewritten in place; it was NOT removed and is still on disk",
            claimed_path.display()
        )),
        Ok(_) => None,
        Err(error) => Some(format!(
            "the claimed {noun} at {} could not be read for content verification ({error}); it was NOT removed",
            claimed_path.display()
        )),
    }
}

fn remove_claimed_file(
    file: &std::fs::File,
    claimed_path: &std::path::Path,
    noun: &str,
    expected: Option<&[u8]>,
) -> String {
    #[cfg(not(unix))]
    let _ = file; // the fallback removes by path; the handle adds nothing there
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let claimed_ino = match file.metadata() {
            Ok(meta) => meta.ino(),
            Err(error) => {
                return format!(
                    "the claimed {noun} at {} could not be identified through its handle ({error}); it was NOT removed",
                    claimed_path.display()
                );
            }
        };
        match std::fs::symlink_metadata(claimed_path) {
            Ok(meta) if meta.ino() == claimed_ino => {
                if let Some(refusal) = content_rewrite_refusal(claimed_path, noun, expected) {
                    return refusal;
                }
                match std::fs::remove_file(claimed_path) {
                    Ok(()) => format!("the claimed {noun} at {} was removed", claimed_path.display()),
                    Err(error) => format!(
                        "removing the claimed {noun} at {} failed: {error} — the claim file is still on disk",
                        claimed_path.display()
                    ),
                }
            }
            Ok(_) => format!(
                "the {} path {} was reassigned to another file after the claim; that file was NOT removed",
                noun,
                claimed_path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                format!("the claimed {noun} path {} is already gone", claimed_path.display())
            }
            Err(error) => format!(
                "inspecting the claimed {noun} at {} failed: {error}; it was NOT removed",
                claimed_path.display()
            ),
        }
    }
    #[cfg(not(unix))]
    {
        if let Some(refusal) = content_rewrite_refusal(claimed_path, noun, expected) {
            return refusal;
        }
        match std::fs::remove_file(claimed_path) {
            Ok(()) => format!("the claimed {noun} at {} was removed", claimed_path.display()),
            Err(error) => format!(
                "removing the claimed {noun} at {} failed: {error} — the claim file is still on disk",
                claimed_path.display()
            ),
        }
    }
}

/// Whether a [`remove_claimed_file`] disposition reports a clean removal.
fn removed_cleanly(disposition: &str) -> bool {
    disposition.ends_with(" was removed")
}

/// A backup path no other preparation can be holding. The exclusive create
/// that consumes the name is the final authority: a collision retries on a
/// fresh candidate instead of replacing.
fn unique_backup_path(bindings: &std::path::Path) -> std::path::PathBuf {
    unique_sibling(bindings, "mcpstore-backup")
}

/// The pre-commit registry's permission bits (unix): the backup is created
/// with them, so a swap-back hands back the original file identity. A stat
/// failure falls back to owner-only — never world-readable.
#[cfg(unix)]
fn original_mode(bindings: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(bindings)
        .map(|meta| meta.permissions().mode())
        .unwrap_or(0o600)
}

/// No permission bits to preserve off unix; the claim creates owner-only by
/// default.
#[cfg(not(unix))]
fn original_mode(_bindings: &std::path::Path) -> u32 {
    0o600
}

/// Removal of a backup that is no longer needed: the commit succeeded,
/// nothing was modified, or the binding save failed before the registry
/// changed. Identity-verified through the claim's own handle — a backup
/// path that was reassigned after the claim is never unlinked (dashi's
/// round-15 cell: a swapped-in successor file at the backup name used to be
/// deleted by exactly this best-effort path); a non-clean disposition is
/// warned, never silent.
fn drop_backup(backup: Option<&ClaimedBackup>) {
    if let Some(backup) = backup {
        let disposition = backup.remove();
        if !removed_cleanly(&disposition) {
            tracing::warn!(disposition = %disposition, "a commit's backup was not cleanly consumed");
        }
    }
}

/// Discard a commit's backup on a FAILURE return and make its
/// identity-verified disposition part of the error: an unused backup is not
/// silently deleted (a reassigned path is preserved with the successor's
/// file; a failed removal leaves a file nobody declared) — the error says
/// exactly what happened to it.
fn discard_backup(
    backup: Option<ClaimedBackup>,
    mut error: mcpstore::Error,
) -> mcpstore::Error {
    if let Some(backup) = backup {
        let disposition = backup.remove();
        error = mcpstore::Error::new(
            error.code(),
            format!(
                "{}; the commit's unused backup: {disposition}",
                error.message()
            ),
        );
    }
    error
}

/// A unique sibling name for auxiliary files of one registry (backups,
/// consumed versions): nanos plus a process counter. Deterministic-enough
/// uniqueness without a registry of live files — and the exclusive create
/// (for backups) or the atomic move (for consumed versions) is the final
/// authority on ownership.
fn unique_sibling(bindings: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    #[cfg(test)]
    {
        // Test seam: pin the whole candidate NAME for ONE registry path AND
        // ONE purpose (the suffix — backup vs consumed-version candidates
        // are pinned independently), so every attempt of THAT purpose lands
        // on the same planted file — the deterministic way to exhaust the
        // loop. Keyed by (path, purpose) so parallel tests sharing this
        // process never see each other's pin and a pin never hijacks the
        // other purpose's candidates.
        let pinned = PINNED_BACKUP_SUFFIX
            .lock()
            .expect("pinned backup suffix mutex")
            .iter()
            .find(|(key, _)| key.0.as_path() == bindings && key.1 == suffix)
            .map(|(_, pinned)| pinned.clone());
        if let Some(pinned) = pinned {
            return bindings.with_extension(pinned);
        }
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    bindings.with_extension(format!("{nanos}-{seq}.{suffix}"))
}

#[cfg(test)]
static PINNED_BACKUP_SUFFIX: std::sync::Mutex<Vec<((std::path::PathBuf, String), String)>> =
    std::sync::Mutex::new(Vec::new());

/// Test seam for the raw-writer adversary: a raw writer bypasses the
/// registry lock entirely, so its version can land between this commit's
/// snapshot and its verify read even though the commit holds the lock.
/// Setting this plants the bytes right before the NEXT verify read of the
/// named registry — an entry LIST keyed by path, so parallel tests sharing
/// this process arm and consume independently (one slot would let a second
/// test's arming overwrite a first test's in-flight drift).
#[cfg(test)]
static RAW_WRITER_LANDS: std::sync::Mutex<Vec<(std::path::PathBuf, Vec<u8>)>> =
    std::sync::Mutex::new(Vec::new());

/// Land a raw writer's version at the registry (test seam), emulating an
/// independent out-of-protocol writer committing between the snapshot and
/// the verify read.
#[cfg(test)]
fn land_raw_writer_version(bindings: &std::path::Path) {
    let armed = {
        // ONE lock scope: a second .lock() inside this statement would
        // self-deadlock the non-reentrant mutex while the first guard is
        // still alive — and every commit in the process passes through here.
        let mut seam = RAW_WRITER_LANDS.lock().expect("raw writer mutex");
        seam.iter()
            .position(|(path, _)| path == bindings)
            .map(|at| seam.swap_remove(at).1)
    };
    if let Some(bytes) = armed {
        std::fs::write(bindings, bytes).expect("land the raw writer's version");
    }
}

/// Clear THIS registry's seam entry only — a parallel sibling's armed drift
/// for its own fixture must survive this test's teardown.
#[cfg(test)]
fn disarm_raw_writer_seam(bindings: &std::path::Path) {
    RAW_WRITER_LANDS
        .lock()
        .expect("raw writer mutex")
        .retain(|(path, _)| path != bindings);
}

/// Roll the binding registry back to its pre-commit state. The compensation
/// never decides from a read-then-act pair — a writer moving between the
/// check and the rename would be rolled over exactly as if no check existed.
/// Instead it atomically MOVES whatever sits at the registry path to a
/// claimed consumed path first, and only then inspects what it holds:
///
/// - exactly this commit's bytes: ours — the pre-commit bytes are installed
///   back (through the backup path while it still holds this claim, through
///   a re-materialized copy from the claim's in-memory bytes when the path
///   was reassigned, moved away, or unidentifiable — none of those may block
///   the rollback, and none of them may be touched), or the file is removed
///   when no backup exists (the commit created the registry);
/// - a different or UNREADABLE version: an independent writer's commit (or
///   an out-of-protocol edit) — moved back to the registry path with the
///   no-replace install (an occupant that appeared during compensation is
///   preserved along with this copy), the rollback refused, and every path
///   named with its true state: their version live at the registry, this
///   commit's written version GONE (already replaced by theirs — never
///   claimed to be preserved anywhere it is not), the backup's verified
///   recovery path pinned at the end;
/// - no file at all: an independent deletion, which is a commit like any
///   other — the pre-commit backup is NOT resurrected over it, it is
///   preserved and named; with no backup (registry originally absent),
///   absent-now is the restore target reached, i.e. idempotent.
///
/// Every consumption (claim files, the moved-aside copy, the backup) is
/// identity-verified through an open handle before the unlink, so a path
/// reassigned between two steps of the compensation is never destroyed.
/// Every returned error keeps the original ledger error, names the paths of
/// anything left on disk with their real state, and stays retryable:
/// rerunning the activation replans from whatever is current.
fn restore_binding_registry(
    bindings: &std::path::Path,
    backup: Option<ClaimedBackup>,
    written: Option<&[u8]>,
    original_error: mcpstore::Error,
) -> mcpstore::Error {
    // A DIRECTORY at the registry path (an out-of-protocol obstruction)
    // cannot be renamed over a claim file — a directory never replaces a
    // non-directory — so the obstruction case skips the exclusive claim and
    // renames onto a plain fresh name. Regular files keep the claim: their
    // move-aside atomically replaces only this compensation's own claim.
    let obstruction_directory = std::fs::symlink_metadata(bindings)
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    let claimed = if obstruction_directory {
        Ok((unique_sibling(bindings, "mcpstore-consumed"), None))
    } else {
        claim_consumed_path(bindings)
    };
    let (consumed_path, claim_handle) = match claimed {
        Ok(claimed) => claimed,
        Err(error) => {
            return with_recovery_note(
                backup.as_ref(),
                bindings,
                mcpstore::Error::new(
                    mcpstore::FailureCode::Internal,
                    format!(
                        "activation failed ({original_error}); claiming a consumed-version name to move the binding registry aside failed: {error}"
                    ),
                ),
            )
        }
    };
    let consumed = match std::fs::rename(bindings, &consumed_path) {
        Ok(()) => {
            drop(claim_handle);
            classify_consumed(consumed_path, written)
        }
        Err(rename_error) if rename_error.kind() == std::io::ErrorKind::NotFound => {
            ConsumedVersion::Vanished(consume_claim_file(claim_handle, &consumed_path))
        }
        Err(rename_error) => {
            let mut error = mcpstore::Error::new(
                mcpstore::FailureCode::Internal,
                format!(
                    "activation failed ({original_error}); moving the binding registry aside for compensation failed: rename {}: {rename_error}",
                    bindings.display()
                ),
            );
            if let Some(disposition) = consume_claim_file(claim_handle, &consumed_path) {
                error =
                    mcpstore::Error::new(error.code(), format!("{}; {disposition}", error.message()));
            }
            return with_recovery_note(backup.as_ref(), bindings, error);
        }
    };
    #[cfg(test)]
    park_compensation(bindings);
    match (backup, consumed) {
        (Some(backup), ConsumedVersion::Ours(snapshot)) => {
            // The swap-back source must still BE the claim: reassigned AND
            // rewritten-in-place backups are re-materialized from the bytes
            // the claim owns in memory — installing a rewritten file would
            // crown the rewriter's bytes as the registry.
            let restored = match backup.claim_identity() {
                ClaimIdentity::Ours => {
                    install_no_replace(&backup.path, bindings, Some(&backup.bytes))
                }
                ClaimIdentity::Reassigned
                | ClaimIdentity::RewrittenInPlace
                | ClaimIdentity::Vanished
                | ClaimIdentity::Unverifiable(_) => match re_materialize_backup(bindings, &backup) {
                    Ok(fresh) => install_no_replace(&fresh.path, bindings, Some(&fresh.bytes)),
                    Err(error) => PutBack::Failed(error),
                },
            };
            match restored {
                PutBack::Returned => finish_restore(original_error, &snapshot, None),
                PutBack::ReturnedWithStray(copy, stray) => finish_restore(
                    mcpstore::Error::new(
                        original_error.code(),
                        format!(
                            "{}; the registry was restored to its pre-commit bytes, but a stray copy remains at {} (consuming it failed: {stray})",
                            original_error.message(),
                            copy.display()
                        ),
                    ),
                    &snapshot,
                    None,
                ),
                PutBack::Occupied => mcpstore::Error::new(
                    mcpstore::FailureCode::Internal,
                    format!(
                        "activation failed ({original_error}); a newer file appeared at the registry path during compensation and was preserved there, so the rollback was refused — this commit's written version is preserved at {}, and {}",
                        snapshot.path.display(),
                        backup.recovery_note(bindings)
                    ),
                ),
                PutBack::Failed(swap_error) => {
                    match install_no_replace(&snapshot.path, bindings, snapshot.bytes.as_deref()) {
                        PutBack::Returned => mcpstore::Error::new(
                            mcpstore::FailureCode::Internal,
                            format!(
                                "activation failed ({original_error}); restoring the client binding registry also failed: {swap_error} — this commit's written version is live at the registry path again, and {}",
                                backup.recovery_note(bindings)
                            ),
                        ),
                        PutBack::ReturnedWithStray(copy, stray) => mcpstore::Error::new(
                            mcpstore::FailureCode::Internal,
                            format!(
                                "activation failed ({original_error}); restoring the client binding registry also failed: {swap_error} — this commit's written version is live at the registry path again, a stray copy remains at {} ({stray}), and {}",
                                copy.display(),
                                backup.recovery_note(bindings)
                            ),
                        ),
                        PutBack::Occupied => mcpstore::Error::new(
                            mcpstore::FailureCode::Internal,
                            format!(
                                "activation failed ({original_error}); restoring the client binding registry also failed: {swap_error} — a newer file appeared at the registry path and was preserved there, this commit's written version is preserved at {}, and {}",
                                snapshot.path.display(),
                                backup.recovery_note(bindings)
                            ),
                        ),
                        PutBack::Failed(put_back_error) => mcpstore::Error::new(
                            mcpstore::FailureCode::Internal,
                            format!(
                                "activation failed ({original_error}); restoring the client binding registry also failed: {swap_error} — this commit's written version is preserved at {} (moving it back also failed: {put_back_error}), and {}",
                                snapshot.path.display(),
                                backup.recovery_note(bindings)
                            ),
                        ),
                    }
                }
            }
        }
        (Some(backup), ConsumedVersion::Foreign(snapshot)) => foreign_verdict(
            bindings,
            Some(backup),
            snapshot,
            None,
            original_error,
        ),
        (Some(backup), ConsumedVersion::Unverifiable(snapshot, read_error)) => foreign_verdict(
            bindings,
            Some(backup),
            snapshot,
            Some(read_error),
            original_error,
        ),
        (Some(backup), ConsumedVersion::Vanished(leftover)) => {
            let mut error = mcpstore::Error::new(
                mcpstore::FailureCode::Internal,
                format!(
                    "activation failed ({original_error}); the binding registry vanished during compensation — an independent writer deleted it, so the pre-commit registry was NOT restored over that deletion; rerunning the activation replans from the current state"
                ),
            );
            if let Some(disposition) = leftover {
                error =
                    mcpstore::Error::new(error.code(), format!("{}; {disposition}", error.message()));
            }
            with_recovery_note(Some(&backup), bindings, error)
        }
        // Registry originally absent, and it still holds exactly what this
        // commit wrote: swap absence back in (the file at the claimed
        // consumed path is this commit's, so removing it — identity-verified
        // through the classification handle — finishes the restore).
        (None, ConsumedVersion::Ours(snapshot)) => match remove_snapshot(&snapshot) {
            ref disposition if removed_cleanly(disposition) => original_error,
            ref disposition => mcpstore::Error::new(
                original_error.code(),
                format!(
                    "{}; removing the newly created binding registry also failed: {disposition}",
                    original_error.message()
                ),
            ),
        },
        (None, ConsumedVersion::Foreign(snapshot)) => {
            foreign_verdict(bindings, None, snapshot, None, original_error)
        }
        (None, ConsumedVersion::Unverifiable(snapshot, read_error)) => {
            foreign_verdict(bindings, None, snapshot, Some(read_error), original_error)
        }
        // Registry originally absent and it is absent now: the restore
        // target is reached — idempotent. A non-clean claim disposition is
        // still surfaced.
        (None, ConsumedVersion::Vanished(None)) => original_error,
        (None, ConsumedVersion::Vanished(Some(disposition))) => mcpstore::Error::new(
            original_error.code(),
            format!("{}; {disposition}", original_error.message()),
        ),
    }
}

/// The shared verdict for a moved-aside version that is NOT this commit's
/// (or cannot be proven to be): never roll over it. The version is returned
/// to the registry path with the no-replace install — an occupant that
/// appeared during compensation is preserved along with this copy — and the
/// error names every path with its true state, including the fact that this
/// commit's written version was already replaced and is gone (never claimed
/// to be preserved at the consumed path: once the put-back lands, that path
/// no longer exists).
fn foreign_verdict(
    bindings: &std::path::Path,
    backup: Option<ClaimedBackup>,
    snapshot: ConsumedSnapshot,
    read_error: Option<std::io::Error>,
    original_error: mcpstore::Error,
) -> mcpstore::Error {
    let read_error_occurred = read_error.is_some();
    let read_note = read_error
        .map(|error| format!(" (reading it failed: {error})"))
        .unwrap_or_default();
    let verdict = if read_error_occurred {
        "the binding registry could not be read for verification during compensation, so the rollback was refused rather than overwrite an unverifiable version"
    } else if backup.is_none() {
        "the binding registry changed during compensation, so the rollback to absence was refused"
    } else {
        "the binding registry changed during compensation, so the rollback was refused to protect the newer version"
    };
    let backup_note = backup
        .as_ref()
        .map(|claim| claim.recovery_note(bindings))
        .unwrap_or_else(|| "no pre-commit copy existed for this commit".to_string());
    match install_no_replace(&snapshot.path, bindings, snapshot.bytes.as_deref()) {
        PutBack::Returned => {
            // The put-back landed: their version is live at the registry
            // path again and the consumed path no longer exists — the
            // message must not claim this commit's written version is
            // preserved anywhere (it was already replaced and is gone).
            mcpstore::Error::new(
                mcpstore::FailureCode::Internal,
                format!(
                    "activation failed ({original_error}); {verdict} — the newer version is live at the registry path{read_note}, the written version this commit put there was already replaced by that newer version and is gone, and {backup_note}"
                ),
            )
        }
        PutBack::ReturnedWithStray(copy, stray) => mcpstore::Error::new(
            mcpstore::FailureCode::Internal,
            format!(
                "activation failed ({original_error}); {verdict} — the newer version is live at the registry path{read_note}, the written version this commit put there was already replaced by that newer version and is gone, consuming the moved-aside copy at {} failed ({stray}) and it is still on disk, and {backup_note}",
                copy.display()
            ),
        ),
        PutBack::Occupied => mcpstore::Error::new(
            mcpstore::FailureCode::Internal,
            format!(
                "activation failed ({original_error}); {verdict} — a newer file appeared at the registry path during compensation and was preserved there, the version compensation moved aside is preserved at {}{read_note}, and {backup_note}",
                snapshot.path.display()
            ),
        ),
        PutBack::Failed(error) => mcpstore::Error::new(
            mcpstore::FailureCode::Internal,
            format!(
                "activation failed ({original_error}); {verdict} — the version compensation moved aside is preserved at {} (moving it back failed: {error}){read_note}, and {backup_note}",
                snapshot.path.display()
            ),
        ),
    }
}

/// What the compensation found when it moved the registry path aside.
#[derive(Debug)]
enum ConsumedVersion {
    /// Exactly the bytes this commit wrote.
    Ours(ConsumedSnapshot),
    /// A different version: an independent writer's commit.
    Foreign(ConsumedSnapshot),
    /// Present but unreadable — ownership cannot be proven either way. The
    /// read error rides along: the verdict reports the underlying cause
    /// instead of silently dropping it.
    Unverifiable(ConsumedSnapshot, std::io::Error),
    /// Nothing there: an independent deletion. `Some` carries a non-clean
    /// disposition of the claim file this compensation had to consume.
    Vanished(Option<String>),
}

/// The version the compensation moved aside, with the open handle that
/// proves which file the consumed path still holds, and the bytes that were
/// read from it during classification (when they could be read).
#[derive(Debug)]
struct ConsumedSnapshot {
    path: std::path::PathBuf,
    file: Option<std::fs::File>,
    bytes: Option<Vec<u8>>,
}

/// Read the moved-aside registry through an open handle — the same handle
/// stays in the snapshot as the identity proof for its later consumption —
/// and classify it against the bytes this commit wrote. An open failure is
/// NOT collapsed into a generic "could not be opened": the real error rides
/// into the Unverifiable verdict, so the operator sees the actual cause.
fn classify_consumed(consumed_path: std::path::PathBuf, written: Option<&[u8]>) -> ConsumedVersion {
    let mut handle = match std::fs::File::open(&consumed_path) {
        Ok(handle) => handle,
        Err(open_error) => {
            return ConsumedVersion::Unverifiable(
                ConsumedSnapshot {
                    path: consumed_path,
                    bytes: None,
                    file: None,
                },
                open_error,
            );
        }
    };
    use std::io::Read;
    let mut bytes = Vec::new();
    let read = handle.read_to_end(&mut bytes).map(|_| bytes);
    let snapshot = ConsumedSnapshot {
        path: consumed_path,
        bytes: read.as_ref().ok().cloned(),
        file: Some(handle),
    };
    match read {
        Ok(bytes) if Some(bytes.as_slice()) == written => ConsumedVersion::Ours(snapshot),
        Ok(_) => ConsumedVersion::Foreign(snapshot),
        Err(read_error) => ConsumedVersion::Unverifiable(snapshot, read_error),
    }
}

/// Consume the moved-aside copy, identity-verified through the
/// classification handle; without a handle the removal says exactly what it
/// did anyway.
fn remove_snapshot(snapshot: &ConsumedSnapshot) -> String {
    match &snapshot.file {
        Some(file) => remove_claimed_file(
            file,
            &snapshot.path,
            "moved-aside registry",
            snapshot.bytes.as_deref(),
        ),
        None => match std::fs::remove_file(&snapshot.path) {
            Ok(()) => format!(
                "the moved-aside registry at {} was removed",
                snapshot.path.display()
            ),
            Err(error) => format!(
                "removing the moved-aside registry at {} failed: {error} — it is still on disk",
                snapshot.path.display()
            ),
        },
    }
}

/// After a successful no-replace install, consume the moved-aside copy
/// (identity-verified) and fold its disposition into the returned error: a
/// clean removal with nothing else to add returns the base error UNCHANGED
/// (the exact original text), anything else is reported.
fn finish_restore(
    error: mcpstore::Error,
    snapshot: &ConsumedSnapshot,
    note: Option<String>,
) -> mcpstore::Error {
    let disposition = remove_snapshot(snapshot);
    if removed_cleanly(&disposition) && note.is_none() {
        return error;
    }
    let code = error.code();
    let mut text = error.message().to_string();
    if let Some(note) = note {
        text.push_str(&format!("; {note}"));
    }
    if !removed_cleanly(&disposition) {
        text.push_str(&format!("; {disposition}"));
    }
    mcpstore::Error::new(code, text)
}

/// A fresh consumed-version name the compensation owns. The name is claimed
/// by an EXCLUSIVE create first — the move-aside rename then replaces only
/// this compensation's own empty claim, so a planted occupier at a candidate
/// name is never replaced (the claim refuses it and the next candidate is
/// tried); the claim handle is returned so a move-aside that never happens
/// still consumes its claim through an identity-verified removal. The claim
/// is NOT a unix nicety: `rename` replaces an existing destination on
/// Windows too, so without the claim a planted occupier there would be
/// silently overwritten.
fn claim_consumed_path(
    bindings: &std::path::Path,
) -> std::io::Result<(std::path::PathBuf, Option<std::fs::File>)> {
    for _ in 0..8 {
        let candidate = unique_sibling(bindings, "mcpstore-consumed");
        let claim = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&candidate)
            }
            #[cfg(not(unix))]
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
        };
        match claim {
            Ok(claim) => return Ok((candidate, Some(claim))),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    // The loop only continues past an AlreadyExists, so exhaustion means
    // every candidate name stayed occupied.
    Err(std::io::Error::other(
        "no candidate consumed-version name could be claimed (every candidate stayed occupied)",
    ))
}

/// Consume the compensation's claim file after the move-aside never
/// happened (the registry vanished, or the rename failed): identity-verified
/// through the claim's own handle. `Some` marks a non-clean disposition the
/// caller must surface.
fn consume_claim_file(
    claim_handle: Option<std::fs::File>,
    consumed_path: &std::path::Path,
) -> Option<String> {
    let handle = claim_handle?;
    let disposition = remove_claimed_file(&handle, consumed_path, "consumed-version claim", None);
    (!removed_cleanly(&disposition)).then_some(disposition)
}

/// The outcome of a no-replace install.
#[derive(Debug)]
enum PutBack {
    /// The content is live at the target; the source name was consumed.
    Returned,
    /// The content is live at the target but the source copy remains on
    /// disk (consuming it failed); the copy and the reason are named.
    ReturnedWithStray(std::path::PathBuf, std::io::Error),
    /// The target was occupied: nothing was installed, nothing removed.
    Occupied,
    /// Nothing was installed; the source stays at its path.
    Failed(std::io::Error),
}

/// Install the content at `source` onto `target` without ever replacing an
/// occupant. A file source installs through an atomic no-replace hard link
/// — an occupant surfaces as [`PutBack::Occupied`] with NO check-then-act
/// window — and the source name is consumed only after the link landed AND
/// the installed bytes were verified against `expected` (the source's
/// identity was proven moments before the link; the re-read closes the gap
/// an external swap in between would open). A directory source falls back
/// to an absence-verified rename (its check-then-act window is documented
/// residual). A file source on a filesystem that refuses hard links
/// degrades — but ONLY for capability refusals; any other hard-link error
/// fails loud — to a claim-then-rename install: an exclusive empty claim
/// file occupies the target name first (an occupant surfaces as
/// [`PutBack::Occupied`] from the claim, never as a replaced file), then
/// the source renames onto that claim. POSIX has no no-replace rename, so
/// the claim→rename gap stays a residual window; what the claim removes is
/// the old check-then-act gap where ANY absent target admitted a rename.
fn install_no_replace(
    source: &std::path::Path,
    target: &std::path::Path,
    expected: Option<&[u8]>,
) -> PutBack {
    let is_dir = std::fs::symlink_metadata(source)
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    if !is_dir {
        // A held handle on the source pins its inode for the consumption
        // below: the removal re-proves that inode, so a source replaced by
        // an external actor between the link and the cleanup is never
        // unlinked on their behalf.
        let source_handle = std::fs::File::open(source).ok();
        let link_result = {
            #[cfg(test)]
            {
                // Test seam: an injected errno forces the degradation branch
                // deterministically (consumed on read, one shot).
                match SIMULATE_HARDLINK_FAILURE
                    .lock()
                    .expect("simulate-hardlink lock")
                    .take()
                {
                    Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
                    None => std::fs::hard_link(source, target),
                }
            }
            #[cfg(not(test))]
            std::fs::hard_link(source, target)
        };
        match link_result {
            Ok(()) => {
                if let Some(expected) = expected {
                    if std::fs::read(target)
                        .map(|bytes| bytes != expected)
                        .unwrap_or(true)
                    {
                        // The source changed between the identity proof and
                        // the link: this call's link is the only thing at
                        // the target (the no-replace link created it), so it
                        // is unlinked through its own handle — wrong bytes
                        // never sit at the registry path, and a target that
                        // was already replaced again is left alone and said
                        // so.
                        let disposition = std::fs::File::open(target)
                            .map(|handle| {
                                remove_claimed_file(&handle, target, "installed copy", None)
                            })
                            .unwrap_or_else(|error| {
                                format!(
                                    "the installed copy at {} could not be opened for removal ({error}) and is still on disk",
                                    target.display()
                                )
                            });
                        return PutBack::Failed(std::io::Error::other(format!(
                            "the content installed at {} does not match the bytes this caller meant to install — the source {} changed between its identity check and the link; {disposition}; inspect both paths",
                            target.display(),
                            source.display()
                        )));
                    }
                }
                return consume_installed_source(source_handle.as_ref(), source);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return PutBack::Occupied;
            }
            Err(error) if hard_links_unsupported(&error) => {
                // A filesystem that refuses hard links cannot install with
                // the atomic no-replace link. Claim the target name with an
                // exclusive empty file first — an occupant surfaces as
                // [`PutBack::Occupied`] from the claim itself, never as a
                // replaced file — then rename the source onto that claim.
                // The claim's handle identifies what the rename may
                // replace; a failed rename consumes the claim again.
                let claim = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(target)
                    }
                    #[cfg(not(unix))]
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(target)
                };
                let claim = match claim {
                    Ok(claim) => claim,
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        return PutBack::Occupied;
                    }
                    Err(error) => return PutBack::Failed(error),
                };
                #[cfg(test)]
                park_degraded_rename(target);
                return match std::fs::rename(source, target) {
                    Ok(()) => {
                        drop(claim);
                        if let Some(expected) = expected {
                            if std::fs::read(target)
                                .map(|bytes| bytes != expected)
                                .unwrap_or(true)
                            {
                                // The source was swapped between this
                                // call's identity hold and the rename: the
                                // rename installed foreign bytes at a
                                // target THIS call created (through the
                                // claim), so the installed content is
                                // removed through its own handle and the
                                // failure says where things stand.
                                let disposition = std::fs::File::open(target)
                                    .map(|handle| {
                                        remove_claimed_file(&handle, target, "installed copy", None)
                                    })
                                    .unwrap_or_else(|error| {
                                        format!(
                                            "the installed copy at {} could not be opened for removal ({error}) and is still on disk",
                                            target.display()
                                        )
                                    });
                                return PutBack::Failed(std::io::Error::other(format!(
                                    "the content installed at {} does not match the bytes this caller meant to install — the source {} changed between its identity check and the rename; {disposition}; inspect both paths",
                                    target.display(),
                                    source.display()
                                )));
                            }
                        }
                        // The rename consumed the source name by moving it:
                        // nothing is left to clean up at the source path.
                        PutBack::Returned
                    }
                    Err(error) => {
                        let disposition = remove_claimed_file(
                            &claim,
                            target,
                            "degraded-install claim",
                            None,
                        );
                        PutBack::Failed(std::io::Error::other(format!(
                            "{error}; {disposition}"
                        )))
                    }
                };
            }
            Err(error) => {
                // Not a capability refusal (EIO, ENOENT, ...): failing loud
                // beats silently taking the weaker install path.
                return PutBack::Failed(error);
            }
        }
    }
    // Directory sources cannot hard-link at all: the absence-verified
    // rename is their install path, and its check-then-act window is
    // documented residual (a directory at the registry path is already an
    // out-of-protocol obstruction).
    match std::fs::symlink_metadata(target) {
        Ok(_) => PutBack::Occupied,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(test)]
            park_degraded_rename(target);
            match std::fs::rename(source, target) {
                Ok(()) => PutBack::Returned,
                Err(error) => PutBack::Failed(error),
            }
        }
        Err(error) => PutBack::Failed(error),
    }
}

/// Consume the install's source name after its content landed at the
/// target, identity-verified through the held handle (or plain path removal
/// when no handle could be opened).
fn consume_installed_source(
    source_handle: Option<&std::fs::File>,
    source: &std::path::Path,
) -> PutBack {
    match source_handle {
        Some(handle) => {
            #[cfg(test)]
            park_before_source_removal(source);
            match remove_claimed_file(handle, source, "installed source", None) {
                disposition if removed_cleanly(&disposition) => PutBack::Returned,
                disposition => PutBack::ReturnedWithStray(
                    source.to_path_buf(),
                    std::io::Error::other(disposition),
                ),
            }
        }
        None => match std::fs::remove_file(source) {
            Ok(()) => PutBack::Returned,
            Err(error) => PutBack::ReturnedWithStray(source.to_path_buf(), error),
        },
    }
}

/// Whether a hard-link failure is a filesystem CAPABILITY refusal (no hard
/// links here) rather than a transient or occupant condition — only these
/// may degrade to the claim-then-rename install; anything else fails loud
/// instead of silently taking a weaker path. ENOTSUP aliases EOPNOTSUPP on
/// targets where both exist; the lookup tolerates the duplicate.
#[cfg(unix)]
fn hard_links_unsupported(error: &std::io::Error) -> bool {
    const CAPABILITY_ERRNOS: [i32; 5] = [
        libc::EOPNOTSUPP,
        libc::EPERM,
        libc::EXDEV,
        libc::EMLINK,
        libc::ENOSYS,
    ];
    error
        .raw_os_error()
        .is_some_and(|errno| CAPABILITY_ERRNOS.contains(&errno))
}

#[cfg(not(unix))]
fn hard_links_unsupported(_error: &std::io::Error) -> bool {
    // No capability signal exists on this target; every hard-link failure
    // degrades to the claim-then-rename install (whose claim itself fails
    // loud when the real cause is not the filesystem).
    true
}

/// Re-create the pre-commit backup at a fresh exclusive name from the bytes
/// the claim owns in memory — the recovery source when the original backup
/// path is gone, reassigned, or unidentifiable. The fresh claim carries the
/// same exclusive-create proof and permission bits as the original.
fn re_materialize_backup(
    bindings: &std::path::Path,
    backup: &ClaimedBackup,
) -> std::io::Result<ClaimedBackup> {
    claim_backup_file(&unique_backup_path(bindings), &backup.bytes, backup.mode)
}

/// Append the verified recovery note (the pinned path at the END of the
/// message, so regressions can assert the exact recovery path).
fn with_recovery_note(
    backup: Option<&ClaimedBackup>,
    bindings: &std::path::Path,
    mut error: mcpstore::Error,
) -> mcpstore::Error {
    if let Some(backup) = backup {
        error = mcpstore::Error::new(
            error.code(),
            format!("{} — {}", error.message(), backup.recovery_note(bindings)),
        );
    }
    error
}

/// Intentional recovery from a preserved pre-commit copy that a failed
/// commit's error named (a "preserved at {path}" note): validate the copy
/// still parses as a binding registry, then install it onto the registry
/// path with the same no-replace install the compensation uses — a live
/// registry there is refused (a conflict naming both paths), never
/// overwritten; the copy is consumed on success. Unlike the automatic
/// compensation this acts only when the caller names the path, so an
/// independent deletion of the live registry is still never resurrected by
/// anything automatic — this entry runs when a human decides the deletion
/// was not wanted, from the exact path the error first reported.
pub(crate) fn restore_preserved_client_registry(
    bindings: &std::path::Path,
    preserved: &std::path::Path,
) -> mcpstore::Result<()> {
    let bytes = std::fs::read(preserved).map_err(|error| {
        mcpstore::Error::new(
            mcpstore::FailureCode::Internal,
            format!(
                "Failed to read the preserved registry copy {}: {error}",
                preserved.display()
            ),
        )
    })?;
    let registry: mcpstore::client_agent::ClientAgentRegistry =
        serde_json::from_slice(&bytes).map_err(|error| {
            mcpstore::Error::new(
                mcpstore::FailureCode::Internal,
                format!(
                    "The preserved registry copy {} is not a valid binding registry: {error}",
                    preserved.display()
                ),
            )
        })?;
    let _ = registry; // validation only — the copy's exact bytes are what gets installed
    match install_no_replace(preserved, bindings, Some(&bytes)) {
        PutBack::Returned => Ok(()),
        PutBack::ReturnedWithStray(copy, error) => Err(mcpstore::Error::new(
            mcpstore::FailureCode::Internal,
            format!(
                "The preserved copy was installed at {} but consuming the copy at {} failed: {error}",
                bindings.display(),
                copy.display()
            ),
        )),
        PutBack::Occupied => Err(mcpstore::Error::new(
            mcpstore::FailureCode::ConfigConflict,
            format!(
                "{} still holds a binding registry; the preserved copy at {} was NOT installed over it",
                bindings.display(),
                preserved.display()
            ),
        )),
        PutBack::Failed(error) => Err(mcpstore::Error::new(
            mcpstore::FailureCode::Internal,
            format!(
                "Failed to install the preserved registry copy {} onto {}: {error}",
                preserved.display(),
                bindings.display()
            ),
        )),
    }
}

#[cfg(test)]
static HOLD_COMPENSATION: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
static COMPENSATION_PARKED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
static HOLD_BEFORE_SAVE: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
static BEFORE_SAVE_PARKED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test seam: park the commit AFTER its registry write and BEFORE its ledger
/// save, keyed to ONE fixture path like the compensation seam — the window
/// where the lock-scope proof probes that the registry lock is still held
/// (the four shorten-hold mutations release it around the save, and the
/// probe must catch the lock vacated there).
#[cfg(test)]
fn park_before_save(bindings: &std::path::Path) {
    use std::sync::atomic::Ordering;
    let held_for_us = |bindings: &std::path::Path| {
        HOLD_BEFORE_SAVE
            .lock()
            .expect("hold mutex")
            .as_deref()
            == Some(bindings)
    };
    if !held_for_us(bindings) {
        return;
    }
    BEFORE_SAVE_PARKED.store(true, Ordering::SeqCst);
    if !held_for_us(bindings) {
        BEFORE_SAVE_PARKED.store(false, Ordering::SeqCst);
        return;
    }
    while held_for_us(bindings) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    BEFORE_SAVE_PARKED.store(false, Ordering::SeqCst);
}

/// The hold/parked seam state is process-global; the two tests that use the
/// park seam take this lock for their whole body (through the worker join)
/// so their compensation windows never overlap under parallel execution.
#[cfg(test)]
static SEAM_WINDOW: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Test seam: park the compensation AFTER it classified the moved-aside
/// registry, so a regression can plant occupants at the registry path (the
/// put-back target) or at the consumed path (the removal target) inside the
/// window — the deterministic way to prove the no-replace installs and the
/// identity-verified removals. The hold is scoped to ONE fixture path: a
/// test that fails mid-window can never strand an unrelated test's
/// compensation, whose path simply does not match.
#[cfg(test)]
fn park_compensation(bindings: &std::path::Path) {
    use std::sync::atomic::Ordering;
    let held_for_us = |bindings: &std::path::Path| {
        HOLD_COMPENSATION
            .lock()
            .expect("hold mutex")
            .as_deref()
            == Some(bindings)
    };
    if !held_for_us(bindings) {
        return;
    }
    COMPENSATION_PARKED.store(true, Ordering::SeqCst);
    // The hold may have been released between the check and the flag: this
    // worker was never observed parked, so clean the flag and run through.
    if !held_for_us(bindings) {
        COMPENSATION_PARKED.store(false, Ordering::SeqCst);
        return;
    }
    while held_for_us(bindings) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // Self-cleaning: a stale parked flag would let the NEXT test's wait
    // return before its worker even reached the park.
    COMPENSATION_PARKED.store(false, Ordering::SeqCst);
}

#[cfg(test)]
static HOLD_DEGRADED_RENAME: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
static DEGRADED_RENAME_PARKED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test seam: an errno injected here (consumed on read, one shot) forces
/// `install_no_replace`'s hard-link step to fail with exactly that errno,
/// deterministically exercising the capability gate and the degraded
/// claim-then-rename path that real hard-link-less filesystems take.
#[cfg(test)]
static SIMULATE_HARDLINK_FAILURE: std::sync::Mutex<Option<i32>> = std::sync::Mutex::new(None);

/// Test seam: park a degraded rename (the claim-then-rename install and the
/// directory source's absence-verified rename) between its claim/check and
/// its rename, keyed to ONE fixture path like the compensation seam — a
/// test that fails mid-window never strands an unrelated install whose
/// path simply does not match.
#[cfg(test)]
fn park_degraded_rename(target: &std::path::Path) {
    use std::sync::atomic::Ordering;
    let held_for_us = |target: &std::path::Path| {
        HOLD_DEGRADED_RENAME
            .lock()
            .expect("hold mutex")
            .as_deref()
            == Some(target)
    };
    if !held_for_us(target) {
        return;
    }
    DEGRADED_RENAME_PARKED.store(true, Ordering::SeqCst);
    if !held_for_us(target) {
        DEGRADED_RENAME_PARKED.store(false, Ordering::SeqCst);
        return;
    }
    while held_for_us(target) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    DEGRADED_RENAME_PARKED.store(false, Ordering::SeqCst);
}

#[cfg(test)]
static HOLD_SOURCE_REMOVAL: std::sync::Mutex<Option<std::path::PathBuf>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
static SOURCE_REMOVAL_PARKED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test seam: park an install right before it consumes (unlinks) the source
/// name, keyed to ONE fixture path — the deterministic place to make the
/// unlink fail (freeze the fixture directory mid-window) so a put-back that
/// landed but could not consume its source surfaces as
/// [`PutBack::ReturnedWithStray`].
#[cfg(test)]
fn park_before_source_removal(source: &std::path::Path) {
    use std::sync::atomic::Ordering;
    let held_for_us = |source: &std::path::Path| {
        HOLD_SOURCE_REMOVAL
            .lock()
            .expect("hold mutex")
            .as_deref()
            == Some(source)
    };
    if !held_for_us(source) {
        return;
    }
    SOURCE_REMOVAL_PARKED.store(true, Ordering::SeqCst);
    if !held_for_us(source) {
        SOURCE_REMOVAL_PARKED.store(false, Ordering::SeqCst);
        return;
    }
    while held_for_us(source) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    SOURCE_REMOVAL_PARKED.store(false, Ordering::SeqCst);
}

pub(crate) async fn disable_client(state: &ApiState, id: &str) -> mcpstore::Result<()> {
    let _launch = state.gateway_launch.lock().await;
    mcpstore::agents::registry::disable(id, &wired_state_path(state))
}

/// The ledger revoke must wait for any in-flight binding commit: that commit
/// holds the registry lock for its whole plan-write-commit-compensate
/// sequence — including a parked compensation — and only then settles the
/// ledger. Taking the same lock here serializes the revoke behind it, so an
/// uninstall that lands while a commit is mid-flight can never revoke an
/// entry the commit is about to write (which would leave the entry behind).
fn unwire_under_registry_lock(id: &str, ledger: &std::path::Path) -> mcpstore::Result<()> {
    let bindings = ledger.with_file_name("client-agents.json");
    let _registry_lock = mcpstore::client_agent::lock_client_agent_registry(&bindings)?;
    mcpstore::client_wire::unwire_gateway(id, ledger).map(|_| ())
}

pub(crate) async fn uninstall_client(state: &ApiState, id: &str) -> mcpstore::Result<()> {
    let _launch = state.gateway_launch.lock().await;
    let ledger = wired_state_path(state);
    // Settlement before the ledger removal, same as lifecycle changes: a
    // timed-out uninstall must not leave a half-applied removal behind.
    settle_gateway_lifecycle(state).await?;
    match lifecycle_backend(state) {
        Some(backend) => {
            backend
                .commit_mounts(|mounts| {
                    unwire_under_registry_lock(id, &ledger)?;
                    mounts.remove_client_mount(&format!("/mcp/{id}"), id);
                    mounts.publish();
                    Ok(())
                })
                .await?;
        }
        None => {
            unwire_under_registry_lock(id, &ledger)?;
        }
    }
    mcpstore::agents::market::uninstall(&state.store, id).await
}

async fn client_activation<T: PanelCtx>(state: &T, id: &str, active: bool) -> ApiResult {
    let payload = if let Some(daemon) = state.daemon_state() {
        set_activation(daemon, id, active)
            .await
            .map_err(ApiError::from_store)?
    } else {
        use crate::daemon::protocol::KernelOperation::{ClientActivate, ClientDeactivate};
        crate::daemon::client::connect_admin(None)
            .await
            .map_err(ApiError::from_store)?
            .request(
                if active {
                    ClientActivate
                } else {
                    ClientDeactivate
                },
                json!({"id": id}),
                Duration::from_secs(180),
            )
            .await
            .map_err(ApiError::from_store)?
            .0
    };
    Ok(success(
        if active {
            "Client activated"
        } else {
            "Client deactivated"
        },
        payload,
    ))
}

pub(super) async fn gateway_wire<T: PanelCtx>(
    State(state): State<Arc<T>>,
    Query(query): Query<GatewayWireQuery>,
) -> ApiResult {
    client_activation(state.as_ref(), &query.client, true).await
}

pub(super) async fn gateway_unwire<T: PanelCtx>(
    State(state): State<Arc<T>>,
    Query(query): Query<GatewayWireQuery>,
) -> ApiResult {
    client_activation(state.as_ref(), &query.client, false).await
}

pub(super) async fn client_config_import<T: PanelCtx>(
    State(state): State<Arc<T>>,
    headers: axum::http::HeaderMap,
    Json(request): Json<ClientConfigImportRequest>,
) -> ApiResult {
    // The client config is read and parsed on this panel host regardless of the
    // target: a selected daemon receives parsed definitions, never a local path.
    let inspection = inspect_client_config(&request.client, &request.path)
        .map_err(|error| ApiError::invalid_request(error.message().to_string()))?;
    let services = import_selected_services(&inspection, &request.names)
        .map_err(|error| ApiError::invalid_request(error.message().to_string()))?;
    match super::hosts::resolve_selected(state.as_ref(), &headers)? {
        None => match state.daemon_state() {
            // Embedded daemon: definitions land in-process.
            Some(daemon) => import_into_local(daemon, request, services).await,
            // Standalone web panel: the local daemon is just the "local" entry.
            None => {
                let (name, entry) = local_host_entry(state.as_ref())?;
                import_into_selected(state.as_ref(), &name, &entry, &request, services).await
            }
        },
        Some((host_name, entry)) => {
            import_into_selected(state.as_ref(), &host_name, &entry, &request, services).await
        }
    }
}

/// The panel's own daemon: the hosts entry named "local". Missing is a loud
/// error — the panel never falls back to an embedded store.
fn local_host_entry<T: PanelCtx>(
    state: &T,
) -> Result<(String, mcpstore::config::HostEntry), ApiError> {
    super::panel_settings::load_hosts(state.config_manager())
        .entries
        .remove("local")
        .map(|entry| ("local".to_owned(), entry))
        .ok_or_else(|| {
            ApiError::invalid_request(
                "no local daemon: add a 'local' entry to the panel hosts table",
            )
        })
}

/// Local import: definitions land in this daemon's store, scoped to the
/// client's bound agent unless scope=store opts out.
async fn import_into_local(
    state: &ApiState,
    request: ClientConfigImportRequest,
    services: Vec<(String, ServerConfig)>,
) -> ApiResult {
    // Keep plugin deletion and binding mutations serialized through the whole import.
    let _lifecycle = state.gateway_launch.lock().await;
    let daemon = &state.store;
    if mcpstore::agents::by_id(&request.client).is_none() {
        return Err(ApiError::invalid_parameter(
            "Client plugin is no longer enabled",
            Some("client"),
        ));
    }
    for (name, _) in &services {
        if daemon
            .get_definition_config(name)
            .await
            .map_err(ApiError::from_store)?
            .is_some()
        {
            return Err(ApiError::invalid_request(format!(
                "Service {name} already exists in MCPStore, refusing to overwrite"
            )));
        }
    }
    let summaries = services
        .iter()
        .map(|(name, config)| json!({"name": name, "transport": config.infer_transport()}))
        .collect::<Vec<_>>();
    // Default landing scope: the client's bound agent (created on first import/wire);
    // explicit scope=store opts out. Agent visibility in /agents/list comes from these
    // real services — nothing placeholder is added anywhere.
    let scope = match request.scope.as_deref() {
        Some("store") => ScopeRef::Store,
        Some(other) => {
            return Err(ApiError::invalid_request(format!(
                "Invalid scope '{other}'; must be 'store' or 'agent'"
            )))
        }
        None => {
            let agent_registry_path = state
                .config_manager()
                .app_config_path()
                .with_file_name("client-agents.json");
            let agent_id = mcpstore::client_agent::ensure_client_agent_binding(
                &agent_registry_path,
                &request.client,
            )
            .map_err(ApiError::from_store)?;
            ScopeRef::Agent { agent_id }
        }
    };
    for (name, mut config) in services {
        if let ScopeRef::Agent { agent_id } = &scope {
            // Stamp the agent ownership into the service config (same shape as the
            // daemon AddService op): scopes.agents[agent_id] on the mcpstore extension.
            let previous = config.mcpstore.take();
            let mut scopes = mcpstore::config::ScopeDeclarations::default();
            scopes.agents.insert(
                agent_id.clone(),
                mcpstore::config::ScopeDescriptor::default(),
            );
            config.mcpstore = Some(mcpstore::config::McpStoreExtension {
                scopes,
                lifecycle: previous
                    .as_ref()
                    .and_then(|extension| extension.lifecycle.clone()),
                handshake_mode: previous
                    .as_ref()
                    .and_then(|extension| extension.handshake_mode),
                protocol_version: previous
                    .as_ref()
                    .and_then(|extension| extension.protocol_version.clone()),
                revision: previous
                    .as_ref()
                    .map(|extension| extension.revision)
                    .unwrap_or(1)
                    .max(1),
                extra: previous
                    .map(|extension| extension.extra)
                    .unwrap_or_default(),
            });
        }
        daemon
            .add_service(&name, config)
            .await
            .map_err(ApiError::from_store)?;
    }
    Ok(success(
        "Client config services imported successfully",
        json!({"imported": summaries, "scope": scope}),
    ))
}

/// Cross-resource import: parsed definitions are written to the selected
/// daemon through its /services/:name API. Pre-flight rejects any name that
/// already exists there instead of overwriting. The remote batch is not one
/// transaction — every per-service outcome is reported as-is, and already
/// written entries must not be retried as if they had not executed.
/// stdio commands, working dirs and absolute paths from this host keep
/// executing on the selected daemon; nothing about the local path travels.
async fn import_into_selected<T: PanelCtx>(
    state: &T,
    host_name: &str,
    entry: &mcpstore::config::HostEntry,
    request: &ClientConfigImportRequest,
    services: Vec<(String, ServerConfig)>,
) -> ApiResult {
    match request.scope.as_deref() {
        None | Some("store") => {}
        Some(other) => {
            return Err(ApiError::invalid_parameter(
                format!("Invalid scope '{other}'; cross-resource import only supports 'store'"),
                Some("scope"),
            ))
        }
    }
    let client = state.http_client();

    if services.is_empty() {
        return Ok(success(
            "No services selected",
            json!({"imported": [], "failed": [], "scope": "store", "target": host_name}),
        ));
    }

    // Find the reachable candidate with a GET probe (GETs rotate candidates).
    let mut selected_base = None;
    let mut last_error = String::from("no candidate URLs configured");
    for base in &entry.urls {
        let probe = super::hosts::join_url(base, &format!("/services/{}", services[0].0))
            .map_err(|(_, message)| ApiError::invalid_request(message))?;
        match client.get(probe).send().await {
            Ok(response) => {
                selected_base = Some(base.clone());
                if response.status().is_success() {
                    return Err(ApiError::invalid_request(format!(
                        "host {host_name} already has service {}, refusing to overwrite",
                        services[0].0
                    )));
                }
                break;
            }
            Err(error) => last_error = error.to_string(),
        }
    }
    let Some(base) = selected_base else {
        return Err(ApiError::invalid_request(format!(
            "host {host_name} unreachable ({last_error}), nothing written"
        )));
    };

    // Pre-flight every name on the reachable base before writing any: a
    // conflict rejects the whole import instead of overwriting.
    for (name, _) in &services {
        let url = super::hosts::join_url(&base, &format!("/services/{name}"))
            .map_err(|(_, message)| ApiError::invalid_request(message))?;
        let response = client.get(url).send().await.map_err(|error| {
            ApiError::invalid_request(format!(
                "host {host_name} preflight for {name} failed: {error}"
            ))
        })?;
        match response.status() {
            status if status.as_u16() == 404 => {}
            status if status.is_success() => {
                return Err(ApiError::invalid_request(format!(
                    "host {host_name} already has service {name}, refusing to overwrite"
                )))
            }
            status => {
                return Err(ApiError::invalid_request(format!(
                    "host {host_name} preflight for {name} returned {status}, nothing written"
                )))
            }
        }
    }

    let mut imported = Vec::new();
    let mut failed = Vec::new();
    for (name, config) in &services {
        let summary = json!({"name": name, "transport": config.infer_transport()});
        let url = match super::hosts::join_url(&base, &format!("/services/{name}")) {
            Ok(url) => url,
            Err((_, message)) => {
                failed.push(json!({"name": name, "error": message}));
                continue;
            }
        };
        let body = match serde_json::to_value(config) {
            Ok(body) => body,
            Err(error) => {
                failed.push(json!({"name": name, "error": error.to_string()}));
                continue;
            }
        };
        match client.post(url).json(&body).send().await {
            Ok(response) if response.status().is_success() => imported.push(summary),
            Ok(response) => failed.push(json!({
                "name": name,
                "error": format!("host {host_name} returned status {}", response.status()),
            })),
            Err(error) => failed.push(json!({"name": name, "error": error.to_string()})),
        }
    }
    if imported.is_empty() && !failed.is_empty() {
        let names = failed
            .iter()
            .filter_map(|item| item["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(ApiError::invalid_request(format!(
            "Cross-resource import to {host_name} failed entirely: {names}"
        )));
    }
    Ok(success(
        format!("Cross-resource import completed: definitions will execute on {host_name}"),
        json!({"imported": imported, "failed": failed, "scope": "store", "target": host_name}),
    ))
}

/// Best-effort CLI semver; runs off the async runtime with a hard timeout.
pub(super) async fn client_version(Path(client_id): Path<String>) -> ApiResult {
    if mcpstore::agents::by_id(&client_id).is_none() {
        return Err(ApiError::invalid_parameter(
            format!("unknown client: {client_id}"),
            Some("client_id"),
        ));
    }
    let probe_id = client_id.clone();
    let version = tokio::time::timeout(
        Duration::from_millis(800),
        tokio::task::spawn_blocking(move || {
            mcpstore::agents::by_id(&probe_id)
                .and_then(|setup| mcpstore::agents::cli_version(setup.as_ref()))
        }),
    )
    .await
    .ok()
    .and_then(|result| result.ok())
    .flatten();
    Ok(success(
        "Client version fetched successfully",
        json!({ "client_id": client_id, "version": version }),
    ))
}

/// Read-only inventory: every known client, discovered, inspected, and matched
/// against the wire ledger. Never writes.
pub(super) async fn clients_list<T: PanelCtx>(
    State(state): State<Arc<T>>,
    Query(query): Query<client_document::WorkspaceQuery>,
    trusted: Option<Extension<panel_auth::TrustedPanel>>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let access = client_document::authorize(trusted, &headers);
    let scoped = access.is_ok();
    if query.workspace.is_some() {
        access?;
    }
    let clients =
        tokio::task::spawn_blocking(move || client_inventory(state.as_ref(), query, scoped))
            .await
            .map_err(|_| ApiError::internal("Client inventory worker failed"))??;
    let mut response = success(
        "Client inventory fetched successfully",
        json!({ "clients": clients }),
    )
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn client_inventory<T: PanelCtx>(
    state: &T,
    query: client_document::WorkspaceQuery,
    scoped: bool,
) -> Result<Vec<Value>, ApiError> {
    let setups = mcpstore::agents::all();
    let mut documents = if scoped {
        mcpstore::client_config::client_inventory_documents(&setups, query.workspace.as_deref())
            .map_err(ApiError::from_store)?
    } else {
        // Public inventory historically shows only the primary document's names.
        // Project paths, readers and scoped entries require document access.
        Value::Null
    };
    let wired = mcpstore::client_wire::load_wired_state(&wired_state_path(state))
        .map_err(ApiError::from_store)?;
    let config = state
        .config_manager()
        .load_app_config_or_default()
        .map_err(|error| ApiError::internal(error.to_string()))?;
    setups
        .iter()
        .map(|setup| {
            let detection = mcpstore::agents::detect(setup.as_ref());
            let detected_by = detection
                .as_ref()
                .map(|detection| serde_json::to_value(detection.by).unwrap_or(Value::Null));
            // Prefer the command-detection path when that is how we found the
            // client; otherwise resolve cli_commands against PATH independently
            // so config_file hits still surface the real binary.
            let executable_path = match &detection {
                Some(detection) if detection.by == mcpstore::agents::DetectedBy::Command => {
                    Some(detection.path.display().to_string())
                }
                _ => mcpstore::agents::cli_executable(setup.as_ref())
                    .map(|path| path.display().to_string()),
            };
            let entry = wired
                .entries
                .iter()
                .find(|entry| entry.client_id == setup.id());
            let mut value = if scoped {
                documents
                    .as_object_mut()
                    .and_then(|rows| rows.remove(setup.id()))
                    .filter(Value::is_object)
                    .ok_or_else(|| ApiError::internal("Missing client inventory summary"))?
            } else {
                public_client_summary(setup.as_ref())
            };
            value["id"] = json!(setup.id());
            value["label"] = json!(setup.label());
            value["detected_by"] = json!(detected_by);
            value["executable_path"] = json!(executable_path);
            value["wired"] = json!(entry.is_some());
            value["wired_url"] = json!(entry.map(|entry| gateway_entry_url(
                &config.gateway.host,
                config.gateway.port,
                &entry.client_id,
            )));
            // Entry-shape rules from the plugin manifest: the panel renders its
            // "add MCP" form from these instead of guessing field names.
            value["entry_schema"] = setup
                .entry_schema()
                .and_then(|schema| serde_json::to_value(schema).ok())
                .unwrap_or(Value::Null);
            Ok(value)
        })
        .collect()
}

fn public_client_summary(setup: &dyn mcpstore::agents::ClientSetup) -> Value {
    let document = mcpstore::agents::first_writable_document(setup);
    let inspection = document
        .as_ref()
        .and_then(|path| inspect_client_config(setup.id(), path).ok());
    let config_path = document
        .clone()
        .or_else(|| setup.writable_paths().into_iter().next());
    json!({
        "config_path": config_path.unwrap_or_default(),
        "config_exists": document.is_some(),
        "mcp_servers": inspection.as_ref().map(|report| report.services.iter().map(|service| &service.name).collect::<Vec<_>>()),
        "unsupported_fields": inspection.map(|report| report.unsupported_fields).unwrap_or_default(),
        "items": [],
        "diagnostics": [],
    })
}

#[cfg(test)]
mod tests {
    use super::{
        fail_gateway, gateway_entry_host, gateway_entry_url, gateway_internal_router,
        gateway_stop, parse_gateway_boot_line, set_activation, uninstall_client,
        unwind_launch_added_task, update_gateway_boot, wait_backend_unwind_settled,
        wired_state_path,
    };
    use crate::commands::api::{state_for_store, BackendObservation, GatewayProcess};
    use crate::commands::gateway_cmd::GatewayRuntime;
    use crate::gateway::{GatewayBoot, GatewayBootPhase, GatewayLaunchDescriptor, GatewayOptions};
    use mcpstore::ScopeRef;
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt as _;

    /// The recovery note's tail contract: the note ENDS with the restore
    /// hint `... restore-client-registry {path}` — the pinned path stays
    /// machine-findable at the very end, now inside a runnable command.
    fn pinned_recovery_path(text: &str) -> String {
        text.rsplit("mcpstore config restore-client-registry ")
            .next()
            .expect("the restore hint")
            .split('`')
            .next()
            .expect("the pinned path inside the hint")
            .to_string()
    }

    /// An isolated store whose config, ledger, wired state and telemetry db
    /// all colocate under one temp directory (same pattern as gateway/tests.rs).
    fn isolated_store() -> (Arc<mcpstore::MCPStore>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rr01-gw-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp config dir");
        let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
            config_path: Some(dir.join("mcp.json").display().to_string()),
            store: Some(mcpstore::JsonStoreConfig::memory()),
            ..mcpstore::StoreOptions::default()
        })
        .expect("memory store");
        (store, dir)
    }

    async fn runtime_with_hot_mount(
        store: &Arc<mcpstore::MCPStore>,
        hot: bool,
    ) -> Arc<GatewayRuntime> {
        let options = GatewayOptions {
            agent_scopes: hot.then(|| vec!["hot".to_string()]).unwrap_or_default(),
            ..GatewayOptions::default()
        };
        GatewayRuntime::build(Arc::clone(store), options, None)
            .await
            .expect("gateway runtime builds")
    }

    /// A sleeping child process for a launch fixture; dropped children are
    /// killed so an aborted test cannot leak a process.
    fn sleep_child() -> tokio::process::Child {
        tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("sleep child spawns")
    }

    fn launch_process(pid: u32, generation: u64) -> GatewayProcess {
        GatewayProcess {
            child: sleep_child(),
            pid,
            generation,
            calls_url: String::new(),
            projection_url: String::new(),
            descriptor: GatewayLaunchDescriptor {
                url: String::new(),
            },
            summary: serde_json::json!({}),
        }
    }

    /// Register the reuse-launch shape: the slot ends holding `runtime` as
    /// both its candidate and its displaced backend, under `generation`.
    fn reuse_launch_slot(state: &crate::commands::api::ApiState, runtime: &Arc<GatewayRuntime>) -> u64 {
        let mut slot = state.gateway_backend.lock().expect("slot lock");
        slot.register(Arc::clone(runtime), Vec::new());
        slot.register(Arc::clone(runtime), Vec::new())
    }

    /// Park the periodic reconcile: the barrier holds the update lock inside
    /// `park_reconcile`, so every unwind and lifecycle commit queues behind it.
    fn hold_update_lock(
        runtime: &Arc<GatewayRuntime>,
    ) -> (
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let barrier = {
            let runtime = Arc::clone(runtime);
            tokio::spawn(async move { runtime.park_reconcile(release_rx).await })
        };
        (release_tx, barrier)
    }

    /// The slot's runtime through the adjudicated access path — the same
    /// path production readers take. An in-flight unwind never hands the
    /// raw runtime back.
    fn ready_runtime(slot: &crate::commands::api::GatewayBackendSlot) -> Arc<GatewayRuntime> {
        match slot.observe() {
            BackendObservation::Ready(runtime) => runtime,
            BackendObservation::Unwinding(_) => {
                panic!("expected a ready backend; an unwind is in flight")
            }
            BackendObservation::Absent => panic!("expected a ready backend; the slot is empty"),
        }
    }

    #[test]
    fn parses_only_machine_readable_boot_lines() {
        let boot = parse_gateway_boot_line(
            r#"[GATEWAY_BOOT] {"phase":"mounting","done":12,"total":40,"message":"brave_search"}"#,
        )
        .expect("boot marker")
        .expect("valid boot JSON");
        assert_eq!(boot.phase, GatewayBootPhase::Mounting);
        assert_eq!(boot.done, Some(12));
        assert_eq!(boot.total, Some(40));
        assert_eq!(boot.message.as_deref(), Some("brave_search"));
        assert!(boot.phase.is_starting());

        assert!(parse_gateway_boot_line("[GATEWAY] ordinary log").is_none());
        assert!(parse_gateway_boot_line("[GATEWAY_BOOT] not-json")
            .expect("boot marker")
            .is_err());
    }

    #[test]
    fn entry_host_follows_bind_surface() {
        // loopback bind: literal 127.0.0.1
        assert_eq!(gateway_entry_host("127.0.0.1"), "127.0.0.1");
        assert_eq!(gateway_entry_host("localhost"), "127.0.0.1");
        // all-interfaces bind: primary LAN address (deterministic only in
        // that it is a valid, non-loopback IPv4)
        let lan = gateway_entry_host("0.0.0.0");
        let parsed: std::net::IpAddr = lan.parse().expect("lan address parses");
        assert!(!parsed.is_loopback());
        // explicit host passes through untouched
        assert_eq!(gateway_entry_host("192.168.1.10"), "192.168.1.10");
        assert_eq!(
            gateway_entry_host("gateway.example.com"),
            "gateway.example.com"
        );
    }

    #[test]
    fn entry_url_shape_is_stable() {
        let url = gateway_entry_url("127.0.0.1", 1830, "claude-code");
        assert_eq!(url, "http://127.0.0.1:1830/mcp/claude-code");
    }

    /// P1-A: a stop request is only a waiter of the failed launch's unwind —
    /// the independent task is its producer. Dropping the request mid-signal-wait
    /// must not strand the unwind: it finishes on its own, the mount is gone,
    /// and the next reader observes a settled backend without a restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_request_dropped_mid_unwind_still_settles_the_backend() {
        let (store, _dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        let runtime = runtime_with_hot_mount(&store, true).await;
        assert!(runtime.covers(&ScopeRef::Agent {
            agent_id: "hot".into()
        }));
        // The reuse-launch shape: the second registration adds the hot scope
        // while keeping the runtime as both candidate and displaced backend.
        let generation = {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            slot.register(Arc::clone(&runtime), Vec::new());
            slot.register(Arc::clone(&runtime), vec!["hot".to_string()])
        };
        *state.gateway.lock().expect("gateway lock") =
            Some(launch_process(424_242, generation));
        *state.gateway_boot.lock().expect("boot lock") =
            Some(GatewayBoot::new(GatewayBootPhase::Mounting));

        let (release_tx, _barrier) = hold_update_lock(&runtime);
        tokio::time::sleep(Duration::from_millis(100)).await;

        let stop = tokio::spawn(gateway_stop(axum::extract::State(Arc::clone(&state))));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while state
            .gateway_backend
            .lock()
            .expect("slot lock")
            .in_flight_unwind()
            .is_none()
        {
            assert!(std::time::Instant::now() < deadline, "stop never reached the handover");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!stop.is_finished(), "stop waits on the unwind signal");
        // The client gives up: the request future dies mid-signal-wait.
        stop.abort();
        let _ = stop.await;

        release_tx.send(()).expect("barrier release");
        tokio::time::timeout(Duration::from_secs(5), wait_backend_unwind_settled(&state))
            .await
            .expect("the handed-over unwind settles without its request");
        assert!(
            state
                .gateway_backend
                .lock()
                .expect("slot lock")
                .in_flight_unwind()
                .is_none(),
            "a settled unwind leaves no pending record"
        );
        assert!(
            !runtime.covers(&ScopeRef::Agent {
                agent_id: "hot".into()
            }),
            "the launch's hot-added mount is unwound"
        );
        let response = runtime
            .handle(
                axum::http::Request::builder()
                    .uri("/mcp/hot")
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await;
        assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
    }

    /// P1-A: the internal dispatch face waits out an in-flight unwind before
    /// trusting the restored backend's mount table, then serves the
    /// post-unwind table — never the mount that is about to vanish.
    #[tokio::test(flavor = "multi_thread")]
    async fn internal_face_waits_out_a_pending_unwind_before_dispatch() {
        let (store, _dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        let runtime = runtime_with_hot_mount(&store, true).await;
        let generation = {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            slot.register(Arc::clone(&runtime), Vec::new());
            slot.register(Arc::clone(&runtime), vec!["hot".to_string()])
        };
        let (restored, added, signal) = state
            .gateway_backend
            .lock()
            .expect("slot lock")
            .restore(generation)
            .expect("the pending unwind is recorded");
        let (release_tx, _barrier) = hold_update_lock(&runtime);
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The real producer: an independent task, no request attached.
        tokio::spawn(unwind_launch_added_task(
            Arc::clone(&state.gateway_backend),
            restored,
            added,
            Arc::clone(&signal),
        ));

        let request = axum::http::Request::builder()
            // The proxy children dial the nested face with the prefix; the
            // nest strips it before the backend dispatch sees the mount path.
            .uri("/internal/gateway/mcp/hot")
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {}", state.gateway_token),
            )
            .body(axum::body::Body::empty())
            .expect("request");
        let served = tokio::spawn(gateway_internal_router(Arc::clone(&state)).oneshot(request));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !served.is_finished(),
            "the internal face waits out the pending unwind"
        );
        release_tx.send(()).expect("barrier release");
        let response = tokio::time::timeout(Duration::from_secs(5), served)
            .await
            .expect("the face answers once the unwind settles")
            .expect("join")
            .expect("router service is infallible");
        assert_eq!(
            response.status(),
            axum::http::StatusCode::NOT_FOUND,
            "the unwound mount no longer dispatches"
        );
        assert!(
            state
                .gateway_backend
                .lock()
                .expect("slot lock")
                .in_flight_unwind()
                .is_none()
        );
    }

    /// P1-A slot invariant: taking the object is the adjudication point — an
    /// in-flight unwind hands the reader its signal, never the runtime the
    /// unwind is still deleting from; an empty slot is Absent; and a stale
    /// pending record whose target is no longer the slot's runtime stops
    /// gating.
    #[tokio::test(flavor = "multi_thread")]
    async fn observe_hands_the_signal_not_the_unwinding_runtime() {
        let (store, _dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        assert!(matches!(
            state.gateway_backend.lock().expect("slot lock").observe(),
            BackendObservation::Absent,
        ));
        let runtime = runtime_with_hot_mount(&store, true).await;
        let generation = {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            slot.register(Arc::clone(&runtime), Vec::new());
            slot.register(Arc::clone(&runtime), vec!["hot".to_string()])
        };
        // The failed launch hands back its additions as a pending unwind.
        let (restored, added, signal) = state
            .gateway_backend
            .lock()
            .expect("slot lock")
            .restore(generation)
            .expect("the pending unwind is recorded");
        assert_eq!(added, vec!["hot".to_string()]);
        {
            let slot = state.gateway_backend.lock().expect("slot lock");
            match slot.observe() {
                BackendObservation::Unwinding(observed) => assert!(
                    Arc::ptr_eq(&observed, &signal),
                    "the reader waits on the launch's own signal"
                ),
                _ => panic!("an in-flight unwind must gate the observation"),
            }
        }
        // A newer registration replaces the slot's runtime, so the pending
        // record's target no longer matches: it must stop gating.
        let newer = runtime_with_hot_mount(&store, true).await;
        assert!(
            !Arc::ptr_eq(&newer, &restored),
            "the sculpt needs a runtime the pending unwind does not target"
        );
        {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            slot.register(Arc::clone(&newer), Vec::new());
        }
        {
            let slot = state.gateway_backend.lock().expect("slot lock");
            match slot.observe() {
                BackendObservation::Ready(observed) => assert!(
                    Arc::ptr_eq(&observed, &newer),
                    "a stale pending record must not gate the newer runtime"
                ),
                _ => panic!("a stale pending record must not gate the observation"),
            }
        }
    }

    /// P1-A: the stop's terminal boot verdict lands before its first await,
    /// so a client that drops the request during the unwind wait still leaves
    /// a Failed boot — the first query after the disconnect sees a terminal
    /// phase instead of a starting one that blocks the next launch.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_dropped_before_unwind_leaves_a_terminal_boot() {
        let (store, _dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        let runtime = runtime_with_hot_mount(&store, true).await;
        let generation = {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            slot.register(Arc::clone(&runtime), Vec::new());
            slot.register(Arc::clone(&runtime), vec!["hot".to_string()])
        };
        *state.gateway.lock().expect("gateway lock") =
            Some(launch_process(424_243, generation));
        *state.gateway_boot.lock().expect("boot lock") =
            Some(GatewayBoot::new(GatewayBootPhase::Mounting));

        let (release_tx, _barrier) = hold_update_lock(&runtime);
        tokio::time::sleep(Duration::from_millis(100)).await;

        let stop = tokio::spawn(gateway_stop(axum::extract::State(Arc::clone(&state))));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while state
            .gateway_backend
            .lock()
            .expect("slot lock")
            .in_flight_unwind()
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "stop never reached the handover"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The client gives up: the request future dies mid-signal-wait.
        stop.abort();
        let _ = stop.await;

        release_tx.send(()).expect("barrier release");
        tokio::time::timeout(Duration::from_secs(5), wait_backend_unwind_settled(&state))
            .await
            .expect("the handed-over unwind settles without its request");
        let boot = state
            .gateway_boot
            .lock()
            .expect("boot lock")
            .clone()
            .expect("the stop recorded a boot verdict");
        assert_eq!(
            boot.phase,
            GatewayBootPhase::Failed,
            "a dropped stop still leaves a terminal boot"
        );
        assert!(
            !boot.phase.is_starting(),
            "the failed boot is terminal: no starting phase survives the disconnect"
        );
    }

    /// P1-B: the production activation entry seeds a legal `bindings` map (a
    /// custom agent binding for the activated client plus an unrelated
    /// client's binding), and the ledger save is poisoned (its temp path is
    /// a directory, so the temp write fails after the binding persisted).
    /// The activation fails, the binding registry comes back byte-for-byte,
    /// and a cold registry (no file) stays absent — removing the production
    /// rollback calls turns this red.
    #[test]
    fn failed_ledger_save_restores_seeded_bindings_through_activation() {
        mcpstore::agents::registry::install_for_tests();
        // The full rollback matrix: with and without a live backend (the
        // commit-closure path vs the ledger-only path) × a seeded registry
        // vs none × a seeded ledger vs none. Every seeded cell must restore
        // the exact bytes — custom binding AND the unrelated client, and the
        // unrelated ledger entry with its non-default expose — and name the
        // failing stage and ledger path; every cold cell must leave absence
        // as absence on BOTH files: no registry resurrection, no ledger
        // conjured by a failure.
        let ledger_seed = br#"{
  "entries": [
    {
      "client_id": "ledger-other",
      "applied_at_unix_ms": 7,
      "expose": {
        "tool": true,
        "prompt": false,
        "resource": false,
        "openapi": false,
        "service": false,
        "kv": false,
        "search": false
      }
    }
  ]
}"#;
        for warm in [true, false] {
            for seeded_case in [true, false] {
                for ledger_seeded_case in [true, false] {
                    let dir = std::env::temp_dir().join(format!(
                        "rr01-bind-{}-{}-{}-{}",
                        warm,
                        seeded_case,
                        ledger_seeded_case,
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .expect("clock")
                            .as_nanos()
                    ));
                    std::fs::create_dir_all(&dir).expect("temp dir");
                    let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
                        config_path: Some(dir.join("mcp.json").display().to_string()),
                        store: Some(mcpstore::JsonStoreConfig::memory()),
                        ..mcpstore::StoreOptions::default()
                    })
                    .expect("memory store");
                    let state = state_for_store(store);
                    let ledger = wired_state_path(&*state);
                    if ledger_seeded_case {
                        std::fs::write(&ledger, ledger_seed).expect("seed the ledger");
                    }
                    // Poison the ledger's temp write path: save persists via
                    // `path.with_extension("mcpstore-tmp")` + rename, so a directory
                    // parked there fails the ledger write after the binding landed.
                    std::fs::create_dir_all(ledger.with_extension("mcpstore-tmp"))
                        .expect("poison tmp");
                    let bindings = ledger.with_file_name("client-agents.json");
                    let seeded = br#"{"bindings":{"detected-only":{"agent_id":"custom-scope","created_at_unix_ms":42},"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#;
                    if seeded_case {
                        std::fs::write(&bindings, seeded).expect("seed the binding registry");
                        #[cfg(unix)]
                        std::fs::set_permissions(
                            &bindings,
                            std::os::unix::fs::PermissionsExt::from_mode(0o600),
                        )
                        .expect("seed permissions");
                    }
                    if warm {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .expect("runtime")
                            .block_on(async {
                                super::ensure_gateway_backend(&state, &GatewayOptions::default())
                                    .await
                                    .expect("backend builds")
                                    .0
                            });
                        state
                            .gateway_backend
                            .lock()
                            .expect("slot lock")
                            .register(runtime, Vec::new());
                    }
                    let activation = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime")
                        .block_on(async { set_activation(&state, "detected-only", true).await });

                    let error =
                        activation.expect_err("the poisoned ledger write fails the activation");
                    assert_eq!(error.code(), mcpstore::FailureCode::Internal);
                    assert!(
                        error.to_string().contains("Failed to save"),
                        "the error must name the LEDGER save stage: {error}"
                    );
                    assert!(
                        error.to_string().contains(ledger.to_string_lossy().as_ref()),
                        "the error must name the target ledger path: {error}"
                    );
                    if seeded_case {
                        assert_eq!(
                            std::fs::read(&bindings).expect("registry present").as_slice(),
                            &seeded[..],
                            "the failed activation restores the seeded registry's bytes (warm={warm})"
                        );
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let mode = std::fs::metadata(&bindings)
                                .expect("registry metadata")
                                .permissions()
                                .mode();
                            assert_eq!(
                                mode & 0o777,
                                0o600,
                                "the swap-back restores the original permission bits: {mode:o}"
                            );
                        }
                    } else {
                        assert!(
                            !bindings.exists(),
                            "the absent registry stays absent (warm={warm})"
                        );
                    }
                    if ledger_seeded_case {
                        assert_eq!(
                            std::fs::read(&ledger).expect("ledger present").as_slice(),
                            &ledger_seed[..],
                            "the original ledger must survive the failed activation untouched (warm={warm})"
                        );
                    } else {
                        assert!(
                            !ledger.exists(),
                            "a failure must not conjure the ledger (warm={warm})"
                        );
                    }
                    std::fs::remove_dir_all(dir).ok();
                }
            }
        }
    }

    /// An activation whose binding is already correct must not write the
    /// registry at all: a ledger failure then surfaces as the bare ledger
    /// error — no compensation write, no inode or permission churn — even
    /// with the binding's own temp path sabotaged (a no-op never touches it).
    #[test]
    fn an_unchanged_binding_needs_no_compensation_or_registry_rewrite() {
        #[cfg(unix)]
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        mcpstore::agents::registry::install_for_tests();
        let dir = std::env::temp_dir().join(format!(
            "rr01-noop-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
            config_path: Some(dir.join("mcp.json").display().to_string()),
            store: Some(mcpstore::JsonStoreConfig::memory()),
            ..mcpstore::StoreOptions::default()
        })
        .expect("memory store");
        let state = state_for_store(store);
        let ledger = wired_state_path(&*state);
        let bindings = ledger.with_file_name("client-agents.json");
        // The binding already matches: ensure_client_agent_binding is a no-op.
        let seeded = br#"{"bindings":{"detected-only":{"agent_id":"detected-only","created_at_unix_ms":42},"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#;
        std::fs::write(&bindings, seeded).expect("seed the binding registry");
        #[cfg(unix)]
        let before = {
            std::fs::set_permissions(
                &bindings,
                std::os::unix::fs::PermissionsExt::from_mode(0o600),
            )
            .expect("seed permissions");
            std::fs::metadata(&bindings).expect("seed metadata")
        };

        // Both temp paths are sabotaged; the no-op binding write touches
        // neither, so only the ledger error may surface.
        std::fs::create_dir_all(ledger.with_extension("mcpstore-tmp")).expect("poison ledger tmp");
        // The binding save's actual temp path: `with_extension` swaps the
        // "json" suffix, it does not append to the full file name.
        let binding_tmp = bindings.with_extension("mcpstore-tmp");
        std::fs::create_dir_all(&binding_tmp).expect("poison binding tmp");

        let activation = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async { set_activation(&state, "detected-only", true).await });
        let error = activation.expect_err("the poisoned ledger write fails the activation");
        assert_eq!(error.code(), mcpstore::FailureCode::Internal);
        assert!(
            error.to_string().contains("Failed to save"),
            "the bare ledger error must surface: {error}"
        );
        assert!(
            error.to_string().contains(ledger.to_string_lossy().as_ref()),
            "the error must name the target ledger path: {error}"
        );
        assert!(
            !error.to_string().contains("restoring the client binding registry"),
            "an unmodified binding must not trigger a compensation write: {error}"
        );
        // The surfaced error must be the ledger error VERBATIM: a direct call
        // under the same obstruction produces the expected original — full
        // text and code — so a re-derived error that drops the system error
        // cannot pass.
        let expected = mcpstore::client_wire::wire_gateway("detected-only", &ledger)
            .expect_err("the direct ledger call fails under the same obstruction");
        assert_eq!(
            error.code(),
            expected.code(),
            "the surfaced error keeps the ledger error's code"
        );
        assert_eq!(
            error.to_string(),
            expected.to_string(),
            "the surfaced error is the complete original ledger error, system error included: {error}"
        );

        #[cfg(unix)]
        {
            let after = std::fs::metadata(&bindings).expect("registry metadata");
            assert_eq!(after.ino(), before.ino(), "a no-op must not rewrite the file");
            assert_eq!(
                after.permissions().mode(),
                before.permissions().mode(),
                "a no-op must not change permissions"
            );
        }
        assert_eq!(
            std::fs::read(&bindings).expect("registry present").as_slice(),
            &seeded[..],
            "a no-op must not change bytes"
        );
        assert!(
            std::fs::read_dir(&binding_tmp)
                .expect("poison dir intact")
                .next()
                .is_none(),
            "the no-op binding write must never have touched its temp path"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A failed backup PREPARATION commits nothing: the activation fails
    /// before the binding write, and the registry keeps its exact bytes and
    /// identity. The backup name is unique per commit, so it cannot be
    /// poisoned by name — the fixture DIRECTORY goes read-only instead, and
    /// the backup temp's create fails before any commit write happens.
    #[cfg(unix)]
    #[test]
    fn a_failed_backup_preparation_commits_nothing() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        mcpstore::agents::registry::install_for_tests();
        let dir = std::env::temp_dir().join(format!(
            "rr01-backup-prep-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
            config_path: Some(dir.join("mcp.json").display().to_string()),
            store: Some(mcpstore::JsonStoreConfig::memory()),
            ..mcpstore::StoreOptions::default()
        })
        .expect("memory store");
        let state = state_for_store(store);
        let ledger = wired_state_path(&*state);
        let bindings = ledger.with_file_name("client-agents.json");
        let seeded = br#"{"bindings":{"detected-only":{"agent_id":"custom-scope","created_at_unix_ms":42},"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#;
        std::fs::write(&bindings, seeded).expect("seed the binding registry");
        std::fs::set_permissions(&bindings, PermissionsExt::from_mode(0o600))
            .expect("seed permissions");
        let before = std::fs::metadata(&bindings).expect("seed metadata");
        // The writer lock file pre-exists: OPENING an existing file needs no
        // directory write, so the frozen dir obstructs the backup claim —
        // not the lock acquisition.
        std::fs::write(bindings.with_extension("mcpstore-lock"), b"")
            .expect("pre-create the registry lock file");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("freeze the fixture dir");

        let activation = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async { set_activation(&state, "detected-only", true).await });
        let error = activation.expect_err("the obstructed backup write fails the activation");
        assert!(
            error.to_string().contains("Failed to back up"),
            "the preparation error must surface: {error}"
        );
        assert!(
            error.to_string().contains("client-agents"),
            "the error must name the backup target derived from the registry: {error}"
        );
        let after = std::fs::metadata(&bindings).expect("registry metadata");
        assert_eq!(after.ino(), before.ino(), "nothing may rewrite the registry");
        assert_eq!(
            after.permissions().mode(),
            before.permissions().mode(),
            "the registry keeps its permission bits"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry present").as_slice(),
            &seeded[..],
            "the registry keeps its exact pre-commit bytes"
        );
        assert!(!ledger.exists(), "the ledger must not be written");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("unfreeze the fixture dir");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Compensation never destroys what it cannot verify. Cell 1: the
    /// registry path holds a directory (an out-of-protocol obstruction) —
    /// the compensation moves it aside, cannot prove its version, and moves
    /// it BACK: the obstruction stays at the registry path, the backup stays
    /// named at the exact end of the error (the recovery path is pinned by
    /// an ends-with assertion, so a wrong-named backup cannot pass). Cell 2:
    /// the registry VANISHED — an independent deletion is a commit like any
    /// other, so the pre-commit bytes are NOT resurrected over it; the
    /// backup stays preserved and named.
    #[test]
    #[cfg(unix)]
    fn compensation_never_overwrites_what_it_cannot_verify() {
        mcpstore::agents::registry::install_for_tests();
        let dir = std::env::temp_dir().join(format!(
            "rr01-swap-back-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let seeded = br#"{"bindings":{"detected-only":{"agent_id":"custom-scope","created_at_unix_ms":42},"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#;
        let backup_a = bindings.with_extension("cell-a.mcpstore-backup");
        let backup_b = bindings.with_extension("cell-b.mcpstore-backup");
        let ledger_error = || {
            mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed")
        };

        // Cell 1: the registry path became a directory — unverifiable.
        std::fs::create_dir_all(&bindings).expect("plant a directory at the registry path");
        let claim_a =
            super::claim_backup_file(&backup_a, &seeded[..], 0o600).expect("claim the backup");
        let error = super::restore_binding_registry(
            &bindings,
            Some(claim_a),
            Some(&seeded[..]),
            ledger_error(),
        );
        let text = error.to_string();
        assert!(
            text.contains("ledger save failed"),
            "the original error must surface: {error}"
        );
        assert!(
            text.contains("could not be read for verification"),
            "the error must say why the rollback was refused: {error}"
        );
        assert!(
            text.contains("refused"),
            "the rollback must be a refusal, not a silent overwrite: {error}"
        );
        assert!(
            bindings.is_dir(),
            "the unverifiable occupant must stay live at the registry path"
        );
        let pinned_path = pinned_recovery_path(&text);
        assert!(
            text.ends_with(&format!(
                "{pinned_path}` to install it as the binding registry)"
            )),
            "the error's tail hint names the recovery path: {text}"
        );
        assert_eq!(
            std::path::PathBuf::from(&pinned_path),
            backup_a,
            "the named recovery path must be the actual backup file"
        );
        assert_eq!(
            std::fs::read(&backup_a).expect("backup kept").as_slice(),
            &seeded[..],
            "the backup must keep the only copy of the old registry"
        );
        std::fs::remove_dir_all(&bindings).expect("clear the obstruction");

        // Cell 2: the registry vanished — an independent deletion. The
        // pre-commit bytes are not resurrected over it.
        let claim_b =
            super::claim_backup_file(&backup_b, &seeded[..], 0o600).expect("claim the backup");
        let error = super::restore_binding_registry(
            &bindings,
            Some(claim_b),
            Some(&seeded[..]),
            ledger_error(),
        );
        let text = error.to_string();
        assert!(
            text.contains("vanished during compensation"),
            "the error must name the vanish: {error}"
        );
        assert!(
            text.contains("NOT restored over that deletion"),
            "the error must say the deletion was respected: {error}"
        );
        assert!(
            !bindings.exists(),
            "an independent deletion must stay a deletion"
        );
        let pinned_path = pinned_recovery_path(&text);
        assert!(
            text.ends_with(&format!(
                "{pinned_path}` to install it as the binding registry)"
            )),
            "the error's tail hint names the recovery path: {text}"
        );
        assert_eq!(
            std::fs::read(std::path::PathBuf::from(&pinned_path))
                .expect("backup kept"),
            &seeded[..],
            "the backup stays preserved as the named recovery path"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// P1: an occupant at a backup candidate path — another process's backup,
    /// a restart's leftover, a planted file — is never replaced and never
    /// deleted. The exclusive claim refuses the occupied name; the full
    /// preparation then lands on a different name and the occupant's bytes
    /// and path survive untouched. The retired temp+rename publish REPLACED
    /// the occupant and its failure path DELETED it.
    #[test]
    fn a_backup_claim_never_replaces_or_deletes_an_occupied_name() {
        let dir = std::env::temp_dir().join(format!(
            "rr01-claim-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let registry = dir.join("client-agents.json");
        std::fs::write(&registry, b"{}").expect("seed the registry");
        let planted = dir.join("client-agents.mcpstore-backup");
        const PRIOR: &[u8] = b"{\"bindings\":{\"prior\":true}}";
        std::fs::write(&planted, PRIOR).expect("plant the occupant");

        let error =
            super::claim_backup_file(&planted, b"{\"fresh\":true}", 0o600)
                .expect_err("an occupied candidate name refuses the claim");
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::AlreadyExists,
            "the claim refuses with the already-exists kind: {error}"
        );
        assert_eq!(
            std::fs::read(&planted).expect("occupant intact").as_slice(),
            PRIOR,
            "the occupant's bytes survive the refused claim"
        );

        let backup = super::backup_binding_registry(&registry, Some(b"{}"))
            .expect("backup preparation succeeds")
            .expect("a seeded registry is backed up");
        assert_ne!(
            backup.path, planted,
            "the preparation must consume a different name than the occupied one"
        );
        assert_eq!(
            std::fs::read(&planted).expect("occupant intact").as_slice(),
            PRIOR,
            "the occupant survives the full preparation"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// P1: the retired temp+rename scheme deleted whatever sat at
    /// `{backup}.mcpstore-tmp` when its open failed. No backup temp exists
    /// anymore; a full preparation must leave any such file untouched.
    #[test]
    fn backup_preparation_never_touches_a_planted_temp_shaped_file() {
        let dir = std::env::temp_dir().join(format!(
            "rr01-tmp-shape-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let registry = dir.join("client-agents.json");
        std::fs::write(&registry, b"{}").expect("seed the registry");
        // The retired scheme's temp-name shape over an arbitrary candidate.
        let planted = dir.join("client-agents.arbitrary.mcpstore-backup.mcpstore-tmp");
        const PRIOR: &[u8] = b"planted-temp";
        std::fs::write(&planted, PRIOR).expect("plant the temp-shaped file");

        let backup = super::backup_binding_registry(&registry, Some(b"{}"))
            .expect("backup preparation succeeds")
            .expect("a seeded registry is backed up");
        assert_ne!(backup.path, planted, "the preparation must not consume the planted name");
        assert_eq!(
            std::fs::read(&planted).expect("planted file intact").as_slice(),
            PRIOR,
            "the planted temp-shaped file survives the preparation untouched"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// P1: an independent writer committed a different registry version while
    /// the ledger save was failing. The rollback must REFUSE — swapping the
    /// pre-commit bytes back would destroy the writer's version — and keep
    /// the backup. Same protection for a registry that did not exist
    /// pre-commit: the removal must not delete a file this commit did not
    /// write. The matching-version controls prove the refusal is the only
    /// difference.
    #[test]
    fn the_rollback_refuses_to_overwrite_an_independent_writers_version() {
        let ledger_error = || {
            mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed")
        };
        let dir = std::env::temp_dir().join(format!(
            "rr01-refusal-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let pre = b"{\"pre\":1}" as &[u8];
        let ours = b"{\"ours\":2}" as &[u8];
        let theirs = b"{\"theirs\":3}" as &[u8];

        // With a backup: the file holds someone else's version now.
        let backup1 = dir.join("client-agents.keep1.mcpstore-backup");
        let claim1 = super::claim_backup_file(&backup1, pre, 0o600).expect("claim backup 1");
        std::fs::write(&bindings, theirs).expect("the independent writer's version is live");
        let error = super::restore_binding_registry(
            &bindings,
            Some(claim1),
            Some(ours),
            ledger_error(),
        );
        assert!(
            error.to_string().contains("refused"),
            "the rollback must refuse a newer version: {error}"
        );
        assert!(
            error.to_string().contains("preserved at"),
            "the refusal names the preserved backup: {error}"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry intact").as_slice(),
            theirs,
            "the independent writer's version is untouched"
        );
        assert_eq!(
            std::fs::read(&backup1).expect("backup intact").as_slice(),
            pre,
            "the backup survives the refusal"
        );

        // Control: the file holds exactly what this commit wrote — the
        // rollback lands and consumes the backup.
        let backup2 = dir.join("client-agents.keep2.mcpstore-backup");
        let claim2 = super::claim_backup_file(&backup2, pre, 0o600).expect("claim backup 2");
        std::fs::write(&bindings, ours).expect("restore this commit's version");
        let error = super::restore_binding_registry(
            &bindings,
            Some(claim2),
            Some(ours),
            ledger_error(),
        );
        assert_eq!(
            error.to_string(),
            "internal: ledger save failed",
            "a matching rollback returns the original error alone: {error}"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry restored").as_slice(),
            pre,
            "the matching rollback swaps the pre-commit bytes back"
        );
        assert!(!backup2.exists(), "a successful rollback consumes the backup");

        // Without a backup (registry did not exist pre-commit): the writer's
        // version must not be removed either.
        std::fs::write(&bindings, theirs).expect("the writer's version is live again");
        let error = super::restore_binding_registry(&bindings, None, Some(ours), ledger_error());
        assert!(
            error.to_string().contains("refused"),
            "the rollback to absence must refuse a newer version: {error}"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry intact").as_slice(),
            theirs,
            "the independent writer's version survives the refused removal"
        );

        // Control: still this commit's bytes — absence is restored.
        std::fs::write(&bindings, ours).expect("restore this commit's version");
        let error = super::restore_binding_registry(&bindings, None, Some(ours), ledger_error());
        assert_eq!(
            error.to_string(),
            "internal: ledger save failed",
            "a matching removal returns the original error alone: {error}"
        );
        assert!(!bindings.exists(), "a matching removal restores absence");

        // Unreadable live file, with a backup: ownership cannot be proven —
        // the compensation must neither rename over nor delete it.
        let backup3 = dir.join("client-agents.keep3.mcpstore-backup");
        let claim3 = super::claim_backup_file(&backup3, pre, 0o600).expect("claim backup 3");
        std::fs::write(&bindings, theirs).expect("the writer's version is live");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bindings, PermissionsExt::from_mode(0o000))
                .expect("make the file unreadable");
            let error = super::restore_binding_registry(
                &bindings,
                Some(claim3),
                Some(ours),
                ledger_error(),
            );
            assert!(
                error.to_string().contains("could not be read for verification"),
                "an unreadable version must be reported as unverifiable: {error}"
            );
            assert!(
                error.to_string().contains("refused"),
                "the compensation must refuse an unverifiable version: {error}"
            );
            assert!(
                error.to_string().contains("reading it failed"),
                "the verdict must carry the underlying read error: {error}"
            );
            assert!(
                bindings.exists(),
                "the occupant is still live at the registry path"
            );
            std::fs::set_permissions(&bindings, PermissionsExt::from_mode(0o644))
                .expect("restore permissions to inspect the occupant");
            assert_eq!(
                std::fs::read(&bindings).expect("occupant readable").as_slice(),
                theirs,
                "the occupant's bytes survive the refused compensation"
            );
            assert_eq!(
                std::fs::read(&backup3).expect("backup intact").as_slice(),
                pre,
                "the backup survives the refused compensation"
            );

            // Unreadable live file, no backup: same refusal — never delete
            // what cannot be proven to be ours.
            std::fs::set_permissions(&bindings, PermissionsExt::from_mode(0o000))
                .expect("make the file unreadable again");
            let error =
                super::restore_binding_registry(&bindings, None, Some(ours), ledger_error());
            assert!(
                error.to_string().contains("refused"),
                "the removal must refuse an unverifiable version: {error}"
            );
            assert!(
                bindings.exists(),
                "the occupant is still live at the registry path"
            );
            std::fs::set_permissions(&bindings, PermissionsExt::from_mode(0o644))
                .expect("restore permissions to inspect the occupant");
            assert_eq!(
                std::fs::read(&bindings).expect("occupant readable").as_slice(),
                theirs,
                "the occupant's bytes survive the refused removal"
            );
        }

        // Registry originally absent and absent now: the restore target is
        // reached — idempotent, the original error alone. (The unreadable
        // cell above leaves its occupant live; remove it to model the
        // originally-absent commit.)
        std::fs::remove_file(&bindings).ok();
        let error = super::restore_binding_registry(&bindings, None, Some(ours), ledger_error());
        assert_eq!(
            error.to_string(),
            "internal: ledger save failed",
            "absent and originally absent is idempotent: {error}"
        );
        assert!(!bindings.exists(), "idempotent absence stays absent");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Dashi round-15, ledger cells: a backup path REASSIGNED after the
    /// claim (an external actor's file swapped in at the backup name) is
    /// never deleted by the commit — the identity-verified removal leaves
    /// the successor's file exactly as it is on the success path (drop),
    /// on the refused-commit path (discard, with the reassignment in the
    /// error), and inside the compensation. The retired best-effort
    /// remove-by-name deleted the successor in all of them.
    #[test]
    fn a_reassigned_backup_path_is_never_deleted_by_the_commit() {
        let dir = std::env::temp_dir().join(format!(
            "rr16-drop-reassign-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let registry = dir.join("client-agents.json");
        std::fs::write(&registry, b"{}").expect("seed the registry");
        const SUCCESSOR: &[u8] = br#"{"successor":true}"#;

        // Ledger-success path: the commit succeeded and would drop its
        // backup — but the path now holds the successor's file.
        let backup_a = dir.join("client-agents.drop.mcpstore-backup");
        let claim_a = super::claim_backup_file(&backup_a, b"{\"pre\":1}", 0o600)
            .expect("claim the drop-path backup");
        let _ = std::fs::remove_file(&backup_a);
        std::fs::write(&backup_a, SUCCESSOR).expect("the external actor swaps in B");
        super::drop_backup(Some(&claim_a));
        assert_eq!(
            std::fs::read(&backup_a).expect("successor intact").as_slice(),
            SUCCESSOR,
            "the successor's file survives the success-path cleanup"
        );
        drop(claim_a);

        // Refused-commit path: the discard must report the reassignment.
        let backup_b = dir.join("client-agents.discard.mcpstore-backup");
        let claim_b = super::claim_backup_file(&backup_b, b"{\"pre\":2}", 0o600)
            .expect("claim the discard-path backup");
        let _ = std::fs::remove_file(&backup_b);
        std::fs::write(&backup_b, SUCCESSOR).expect("the external actor swaps in B again");
        let error = super::discard_backup(
            Some(claim_b),
            mcpstore::Error::new(mcpstore::FailureCode::ConfigConflict, "the registry drifted"),
        );
        let text = error.to_string();
        assert!(
            text.contains("reassigned to another file"),
            "the discard must report the reassignment: {error}"
        );
        assert!(
            text.contains("NOT removed"),
            "the discard must say it left the successor alone: {error}"
        );
        assert_eq!(
            std::fs::read(&backup_b).expect("successor intact").as_slice(),
            SUCCESSOR,
            "the successor's file survives the refused-commit cleanup"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Dashi round-15, compensation cells 3 and 4: the compensation's
    /// swap-back re-proves the backup path still holds THIS claim before
    /// installing it. A path reassigned to another actor's file is never
    /// installed as the registry and never deleted — the true pre-commit
    /// bytes come from the claim's in-memory copy at a fresh exclusive
    /// name — and a backup that was moved away entirely is restored from
    /// those same bytes. The retired swap-back-by-name installed B over the
    /// registry (cell 3) and errored claiming A was preserved (cell 4).
    #[test]
    fn a_compromised_backup_path_is_never_installed_or_claimed() {
        let ledger_error = || {
            mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed")
        };
        let dir = std::env::temp_dir().join(format!(
            "rr16-comp-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let pre = b"{\"pre\":1}" as &[u8];
        let ours = b"{\"ours\":2}" as &[u8];
        let successor = br#"{"successor-at-backup":3}"#;

        // Cell 3: ledger failed AND the backup path was swapped to B.
        let backup_a = dir.join("client-agents.cell3.mcpstore-backup");
        let claim_a = super::claim_backup_file(&backup_a, pre, 0o600).expect("claim cell 3");
        std::fs::write(&bindings, ours).expect("this commit's version is live");
        let _ = std::fs::remove_file(&backup_a);
        std::fs::write(&backup_a, successor).expect("the external actor swaps in B");
        let error = super::restore_binding_registry(
            &bindings,
            Some(claim_a),
            Some(ours),
            ledger_error(),
        );
        assert_eq!(
            error.to_string(),
            "internal: ledger save failed",
            "the rollback still completes, from the claim's own bytes: {error}"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry restored").as_slice(),
            pre,
            "the registry holds the TRUE pre-commit bytes, re-materialized"
        );
        assert_eq!(
            std::fs::read(&backup_a).expect("successor intact").as_slice(),
            successor,
            "the successor's file at the old backup path is untouched"
        );
        let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext.to_string_lossy().contains("mcpstore-backup"))
            })
            .collect();
        assert_eq!(
            leftovers.len(),
            1,
            "only the successor's backup file remains (the re-materialized copy was consumed): {leftovers:?}"
        );

        // Cell 4: ledger failed AND the backup was moved away entirely.
        let backup_b = dir.join("client-agents.cell4.mcpstore-backup");
        let claim_b = super::claim_backup_file(&backup_b, pre, 0o600).expect("claim cell 4");
        std::fs::write(&bindings, ours).expect("this commit's version is live");
        std::fs::remove_file(&backup_b).expect("the external actor moves A away");
        let error = super::restore_binding_registry(
            &bindings,
            Some(claim_b),
            Some(ours),
            ledger_error(),
        );
        assert_eq!(
            error.to_string(),
            "internal: ledger save failed",
            "a moved-away backup cannot block the rollback: {error}"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry restored").as_slice(),
            pre,
            "the rollback restores the true pre-commit bytes from the claim"
        );
        assert!(
            !backup_b.exists(),
            "the moved-away backup path stays absent and no false preservation is claimed"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Dashi round-15, P1-5: the compensation's consumed-version name is
    /// claimed by EXCLUSIVE create before the move-aside, so a planted
    /// occupier at the candidate name is never replaced by the move-aside
    /// rename: the claim refuses it, every retry lands on the same pinned
    /// name, and the compensation gives up with the exhaustion error — the
    /// registry untouched, the occupier untouched. Clearing the pin lets a
    /// rerun complete on a fresh name. The retired scheme renamed the
    /// registry ONTO whatever sat at the name and destroyed the occupier.
    #[test]
    fn a_planted_consumed_name_is_claimed_not_replaced() {
        let ledger_error = || {
            mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed")
        };
        let dir = std::env::temp_dir().join(format!(
            "rr16-consumed-claim-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        const PLANTED: &[u8] = b"planted-consumed-occupier";
        // Pin the candidate NAME for the CONSUMED purpose: every
        // consumed-name attempt lands on the planted occupier, so the claim
        // refuses all eight tries.
        super::PINNED_BACKUP_SUFFIX
            .lock()
            .expect("pin mutex")
            .push((
                (bindings.clone(), "mcpstore-consumed".to_string()),
                "pinned-consumed".to_string(),
            ));
        let planted = bindings.with_extension("pinned-consumed");
        std::fs::write(&planted, PLANTED).expect("plant the occupier");
        let ours = b"{\"ours\":2}" as &[u8];
        std::fs::write(&bindings, ours).expect("this commit's version is live");

        let error = super::restore_binding_registry(
            &bindings,
            None,
            Some(ours),
            ledger_error(),
        );
        let text = error.to_string();
        assert!(
            text.contains("no candidate consumed-version name could be claimed"),
            "the exhausted claim gives up honestly: {error}"
        );
        assert_eq!(
            std::fs::read(&planted).expect("occupier intact").as_slice(),
            PLANTED,
            "the planted occupier at the consumed-name candidate is never replaced"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry intact").as_slice(),
            ours,
            "the registry is untouched when the compensation cannot even start"
        );
        let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().contains("mcpstore-consumed"))
            .collect();
        assert!(
            leftovers.iter().all(|path| *path == planted),
            "the failed claim leaves no undeclared files behind: {leftovers:?}"
        );

        // Unpinned rerun: the compensation claims a fresh name and lands.
        super::PINNED_BACKUP_SUFFIX
            .lock()
            .expect("pin mutex")
            .retain(|(key, _)| !(key.0.as_path() == bindings && key.1 == "mcpstore-consumed"));
        let error = super::restore_binding_registry(
            &bindings,
            None,
            Some(ours),
            ledger_error(),
        );
        assert_eq!(
            error.to_string(),
            "internal: ledger save failed",
            "the rerun completes on an uncontended name: {error}"
        );
        assert!(!bindings.exists(), "a matching removal restores absence");
        assert_eq!(
            std::fs::read(&planted).expect("occupier intact").as_slice(),
            PLANTED,
            "the occupier survives the completed compensation too"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Dashi round-15, second P1-5 cell: the moved-aside registry is
    /// classified through a handle, and its later removal re-proves the
    /// consumed path still holds THAT file. Inside the classification→
    /// removal window (the test seam), an external actor swaps in their own
    /// file at the consumed name — the removal must preserve it and say so.
    #[test]
    #[cfg(unix)]
    fn a_reassigned_consumed_path_is_never_deleted() {
        use std::sync::atomic::Ordering;
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        let dir = std::env::temp_dir().join(format!(
            "rr16-consumed-reassign-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let ours = b"{\"ours\":2}" as &[u8];
        std::fs::write(&bindings, ours).expect("this commit's version is live");
        const SUCCESSOR: &[u8] = b"planted-after-classification";

        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = Some(bindings.clone());
        let worker = std::thread::spawn({
            let bindings = bindings.clone();
            move || {
                super::restore_binding_registry(
                    &bindings,
                    None,
                    Some(ours),
                    mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed"),
                )
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !super::COMPENSATION_PARKED.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the compensation never reached its parked classification"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // The compensation has moved the registry aside and classified it.
        let consumed = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.to_string_lossy().contains("mcpstore-consumed")
            })
            .expect("the compensation's consumed path");
        let held = dir.join("held-aside-by-test.json");
        std::fs::rename(&consumed, &held).expect("move the inspected copy away");
        std::fs::write(&consumed, SUCCESSOR).expect("plant the successor at the consumed name");
        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = None;
        let error = worker.join().expect("the compensation joins");

        assert_eq!(
            std::fs::read(&consumed).expect("successor intact").as_slice(),
            SUCCESSOR,
            "the file planted at the consumed name survives the identity-verified removal"
        );
        assert_eq!(
            std::fs::read(&held).expect("held copy intact").as_slice(),
            ours,
            "the inspected copy stays with the test"
        );
        assert!(
            !bindings.exists(),
            "the rollback-to-absence target stays reached"
        );
        let text = error.to_string();
        assert!(
            text.contains("reassigned to another file"),
            "the removal reports the reassignment: {error}"
        );
        assert!(
            text.contains("NOT removed"),
            "the error says the successor was left alone: {error}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, P1-1: a backup rewritten IN PLACE keeps its inode, so the
    /// inode alone cannot bless the swap-back. While the compensation is
    /// parked, the test rewrites the backup at the same inode with foreign
    /// bytes — the swap-back must re-materialize the claim's own bytes and
    /// install THOSE, the rewritten file must not be consumed, and the fully
    /// clean compensation returns the original error unchanged.
    #[test]
    fn a_rewritten_backup_is_never_installed_as_the_registry() {
        use std::sync::atomic::Ordering;
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        let dir = std::env::temp_dir().join(format!(
            "rr17-rewrite-swap-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let pre = b"{\"pre\":1}" as &[u8];
        let ours = b"{\"ours\":2}" as &[u8];
        const REWRITTEN: &[u8] = b"{\"rewriter\":3}";
        std::fs::write(&bindings, ours).expect("this commit's version is live");
        let backup = bindings.with_extension("rr17.mcpstore-backup");
        let claim = super::claim_backup_file(&backup, pre, 0o600).expect("claim the backup");

        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = Some(bindings.clone());
        let worker = std::thread::spawn({
            let bindings = bindings.clone();
            move || {
                super::restore_binding_registry(
                    &bindings,
                    Some(claim),
                    Some(ours),
                    mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed"),
                )
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !super::COMPENSATION_PARKED.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the compensation never reached its parked classification"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        std::fs::write(&backup, REWRITTEN).expect("rewrite the backup in place while parked");
        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = None;
        let error = worker.join().expect("the compensation joins");

        assert_eq!(
            std::fs::read(&bindings).expect("registry present").as_slice(),
            pre,
            "the swap-back installs the claim's own bytes, never the rewrite"
        );
        assert_eq!(
            std::fs::read(&backup).expect("the rewritten backup stays").as_slice(),
            REWRITTEN,
            "the rewritten file is not consumed by the swap-back"
        );
        assert_eq!(
            error.to_string(),
            "internal: ledger save failed",
            "a fully clean compensation returns the original error unchanged: {error}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, P1-1: a backup rewritten in place also refuses its own
    /// cleanup — same inode, different bytes is not identity, so the removal
    /// leaves it on disk and the disposition says exactly that.
    #[test]
    fn a_rewritten_backup_refuses_its_own_cleanup() {
        let dir = std::env::temp_dir().join(format!(
            "rr17-rewrite-cleanup-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let backup = dir.join("client-agents.keep.mcpstore-backup");
        const REWRITTEN: &[u8] = b"{\"rewriter\":3}";
        let claim = super::claim_backup_file(&backup, b"{\"pre\":1}", 0o600).expect("claim");
        std::fs::write(&backup, REWRITTEN).expect("rewrite the backup in place");
        let error = super::discard_backup(
            Some(claim),
            mcpstore::Error::new(mcpstore::FailureCode::Internal, "seed failure"),
        );
        let text = error.to_string();
        assert!(
            text.contains("rewritten in place"),
            "the cleanup reports the rewrite: {error}"
        );
        assert_eq!(
            std::fs::read(&backup).expect("the rewrite survives").as_slice(),
            REWRITTEN,
            "the rewritten file stays on disk"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, P1-5: the moved-aside registry rewritten IN PLACE between
    /// its classification and its removal keeps the consumed path's inode —
    /// the inode alone cannot bless the removal. The cleanup refuses it, the
    /// rewrite stays on disk, and the registry path is never touched.
    #[test]
    #[cfg(unix)]
    fn a_rewritten_consumed_registry_is_never_deleted() {
        use std::sync::atomic::Ordering;
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        let dir = std::env::temp_dir().join(format!(
            "rr17-consumed-rewrite-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let ours = b"{\"ours\":2}" as &[u8];
        const SUCCESSOR: &[u8] = b"rewritten-after-classification";
        std::fs::write(&bindings, ours).expect("this commit's version is live");

        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = Some(bindings.clone());
        let worker = std::thread::spawn({
            let bindings = bindings.clone();
            move || {
                super::restore_binding_registry(
                    &bindings,
                    None,
                    Some(ours),
                    mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed"),
                )
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !super::COMPENSATION_PARKED.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the compensation never reached its parked classification"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let consumed = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().contains("mcpstore-consumed"))
            .expect("the compensation's consumed path");
        std::fs::write(&consumed, SUCCESSOR)
            .expect("rewrite the consumed registry in place while parked");
        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = None;
        let error = worker.join().expect("the compensation joins");

        assert_eq!(
            std::fs::read(&consumed).expect("rewrite intact").as_slice(),
            SUCCESSOR,
            "the rewrite survives the identity-verified removal"
        );
        assert!(
            !bindings.exists(),
            "the rollback-to-absence target stays reached"
        );
        let text = error.to_string();
        assert!(
            text.contains("rewritten in place"),
            "the removal reports the rewrite: {error}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-4: a filesystem that refuses hard links (EOPNOTSUPP
    /// injected through the seam) degrades the install to claim-then-rename
    /// — the exclusive claim occupies the target name first, the source
    /// renames onto it, and the content lands verified with the source
    /// consumed. The retired shape fell through to an absence-verified
    /// rename on ANY hard-link failure, ungated.
    #[test]
    #[cfg(unix)]
    fn a_degraded_install_claims_then_renames_without_replacing_anything() {
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        let dir = std::env::temp_dir().join(format!(
            "rr17-degraded-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let source = dir.join("pre-commit-registry");
        let target = dir.join("client-agents.json");
        const OURS: &[u8] = b"{\"ours\":4}";
        std::fs::write(&source, OURS).expect("the source copy");
        *super::SIMULATE_HARDLINK_FAILURE.lock().expect("seam mutex") =
            Some(libc::EOPNOTSUPP);
        let outcome = super::install_no_replace(&source, &target, Some(OURS));
        assert!(
            matches!(outcome, super::PutBack::Returned),
            "the degraded install returns: {outcome:?}"
        );
        assert_eq!(
            std::fs::read(&target).expect("installed bytes").as_slice(),
            OURS,
            "the content landed at the target through the claim-then-rename"
        );
        assert!(
            !source.exists(),
            "the source name is consumed after the install"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-4: a hard-link failure that is NOT a capability
    /// refusal (EIO — a real fault) fails loud instead of silently taking
    /// the weaker install path.
    #[test]
    #[cfg(unix)]
    fn an_unexpected_hardlink_failure_fails_loud_instead_of_degrading() {
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        let dir = std::env::temp_dir().join(format!(
            "rr17-degraded-loud-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let source = dir.join("pre-commit-registry");
        let target = dir.join("client-agents.json");
        const OURS: &[u8] = b"{\"ours\":4}";
        std::fs::write(&source, OURS).expect("the source copy");
        *super::SIMULATE_HARDLINK_FAILURE.lock().expect("seam mutex") = Some(libc::EIO);
        let outcome = super::install_no_replace(&source, &target, Some(OURS));
        assert!(
            matches!(outcome, super::PutBack::Failed(_)),
            "a non-capability hard-link failure fails loud: {outcome:?}"
        );
        assert!(!target.exists(), "nothing was installed");
        assert!(source.exists(), "the source stays at its path");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-4: an occupant at the target refuses the degraded
    /// install through the exclusive claim itself — the claim surfaces
    /// AlreadyExists, the occupant stays live, the source stays unconsumed,
    /// and no claim file is left behind. A plain rename (the retired
    /// degraded shape) overwrote the occupant.
    #[test]
    #[cfg(unix)]
    fn a_degraded_install_refuses_an_occupant_through_the_exclusive_claim() {
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        let dir = std::env::temp_dir().join(format!(
            "rr17-degraded-occupant-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let source = dir.join("pre-commit-registry");
        let target = dir.join("client-agents.json");
        const OURS: &[u8] = b"{\"ours\":4}";
        const OCCUPANT: &[u8] = b"{\"live-writer\":9}";
        std::fs::write(&source, OURS).expect("the source copy");
        std::fs::write(&target, OCCUPANT).expect("the live occupant");
        *super::SIMULATE_HARDLINK_FAILURE.lock().expect("seam mutex") =
            Some(libc::EOPNOTSUPP);
        let outcome = super::install_no_replace(&source, &target, Some(OURS));
        assert!(
            matches!(outcome, super::PutBack::Occupied),
            "the exclusive claim refuses the occupant: {outcome:?}"
        );
        assert_eq!(
            std::fs::read(&target).expect("occupant bytes").as_slice(),
            OCCUPANT,
            "the occupant stays live at the target"
        );
        assert!(source.exists(), "the source stays unconsumed");
        let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert_eq!(
            leftovers.len(),
            2,
            "no claim file is left behind: {leftovers:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-7: an unreadable moved-aside registry reports the REAL
    /// open error in its verdict — the retired `.ok()` collapsed every open
    /// failure into a generic "could not be opened" string.
    #[test]
    #[cfg(unix)]
    fn an_unreadable_moved_aside_registry_reports_the_real_open_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "rr17-unreadable-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let consumed = dir.join("client-agents.moved");
        std::fs::write(&consumed, b"{\"sealed\":1}").expect("the moved-aside copy");
        std::fs::set_permissions(&consumed, std::fs::Permissions::from_mode(0o000))
            .expect("seal the copy against reads");
        match super::classify_consumed(consumed.clone(), Some(b"{}".as_slice())) {
            super::ConsumedVersion::Unverifiable(_, error) => {
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied,
                    "the real open error rides into the verdict: {error}"
                );
            }
            other => panic!("an unreadable copy is unverifiable: {other:?}"),
        }
        std::fs::set_permissions(&consumed, std::fs::Permissions::from_mode(0o600)).ok();
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-7: an unverifiable moved-aside version is named AS
    /// UNVERIFIABLE even when no pre-commit backup existed — the retired
    /// verdict order let the generic "changed during compensation" text win
    /// and buried the real read failure.
    #[test]
    fn an_unverifiable_verdict_is_named_as_such_even_without_a_backup() {
        let dir = std::env::temp_dir().join(format!(
            "rr17-unverifiable-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let moved = dir.join("client-agents.moved");
        std::fs::write(&moved, b"{\"newer\":5}").expect("the moved-aside copy");
        let snapshot = super::ConsumedSnapshot {
            path: moved.clone(),
            file: None,
            bytes: None,
        };
        let error = super::foreign_verdict(
            &bindings,
            None,
            snapshot,
            Some(std::io::Error::other("disk trouble")),
            mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed"),
        );
        let text = error.to_string();
        assert!(
            text.contains("could not be read for verification"),
            "the unverifiable cause is named: {error}"
        );
        assert!(
            text.contains("disk trouble"),
            "the underlying read error surfaces: {error}"
        );
        assert!(
            !text.contains("changed during compensation"),
            "the unverifiable verdict is distinct from the foreign one: {error}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-7: a moved-aside copy that cannot be CONSUMED after a
    /// successful put-back gets its own verdict arm — the retired shape
    /// merged ReturnedWithStray into Returned and the leftover file went
    /// unreported. The consumption is made to fail deterministically: the
    /// park seam freezes the fixture directory right before the unlink, so
    /// the put-back lands but the source name survives.
    #[test]
    #[cfg(unix)]
    fn a_stray_moved_aside_copy_is_named_in_the_verdict() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::Ordering;
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        let dir = std::env::temp_dir().join(format!(
            "rr17-stray-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let moved = dir.join("client-agents.moved");
        std::fs::write(&moved, b"{\"classified\":4}").expect("the moved-aside copy");
        *super::HOLD_SOURCE_REMOVAL.lock().expect("hold mutex") = Some(moved.clone());
        let worker = std::thread::spawn({
            let bindings = bindings.clone();
            let moved = moved.clone();
            move || {
                super::foreign_verdict(
                    &bindings,
                    None,
                    super::ConsumedSnapshot {
                        path: moved,
                        file: None,
                        bytes: None,
                    },
                    None,
                    mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed"),
                )
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !super::SOURCE_REMOVAL_PARKED.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the put-back never reached its source removal"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("freeze the fixture dir mid-window");
        *super::HOLD_SOURCE_REMOVAL.lock().expect("hold mutex") = None;
        let error = worker.join().expect("the verdict joins");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("unfreeze the fixture dir");
        let text = error.to_string();
        assert!(
            text.contains("still on disk"),
            "the stray copy is named with its path: {error}"
        );
        assert!(
            moved.exists(),
            "the frozen unlink leaves the moved-aside copy in place"
        );
        assert!(
            bindings.exists(),
            "the put-back itself landed despite the stray source"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-7: recovery surfaces carry ONE code prefix (the retired
    /// wrap-Display shape doubled it: "internal: internal: ...") and the
    /// note ends with a RUNNABLE restore command, not just a bare path.
    #[test]
    fn recovery_notes_carry_a_single_code_prefix_and_a_runnable_hint() {
        let dir = std::env::temp_dir().join(format!(
            "rr17-note-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let backup = dir.join("client-agents.note.mcpstore-backup");
        let claim =
            super::claim_backup_file(&backup, b"{\"pre\":1}", 0o600).expect("claim the backup");
        let error = super::with_recovery_note(
            Some(&claim),
            &bindings,
            mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed"),
        );
        let text = error.to_string();
        assert!(
            !text.contains("internal: internal:"),
            "a single code prefix: {error}"
        );
        assert!(
            text.contains("run `mcpstore config restore-client-registry "),
            "the note ends with a runnable restore command: {error}"
        );
        assert!(
            text.ends_with("to install it as the binding registry)"),
            "the runnable hint closes the note: {error}"
        );
        let error = super::discard_backup(
            Some(
                super::claim_backup_file(
                    &dir.join("client-agents.discard.mcpstore-backup"),
                    b"{\"pre\":1}",
                    0o600,
                )
                .expect("claim a second backup"),
            ),
            mcpstore::Error::new(mcpstore::FailureCode::Internal, "seed failure"),
        );
        let text = error.to_string();
        assert!(
            !text.contains("internal: internal:"),
            "the unused-backup disposition keeps a single prefix: {error}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Dashi round-15, P1-4: the put-back never replaces an occupant. While
    /// the compensation holds the moved-aside version (the seam), a raw
    /// writer lands a newer file at the registry path — the no-replace
    /// install refuses, the occupant stays live, and the moved-aside copy is
    /// preserved at its named path. The retired rename put-back overwrote
    /// the occupant in three of the four cell shapes.
    #[test]
    fn an_occupant_at_the_registry_path_survives_the_put_back() {
        use std::sync::atomic::Ordering;
        let dir = std::env::temp_dir().join(format!(
            "rr16-putback-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        let bindings = dir.join("client-agents.json");
        let ours = b"{\"ours\":2}" as &[u8];
        let theirs_before = b"{\"theirs-before\":1}" as &[u8];
        let theirs_after = b"{\"theirs-after\":3}" as &[u8];
        std::fs::write(&bindings, theirs_before).expect("a foreign version is live");

        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = Some(bindings.clone());
        let worker = std::thread::spawn({
            let bindings = bindings.clone();
            move || {
                super::restore_binding_registry(
                    &bindings,
                    None,
                    Some(ours),
                    mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed"),
                )
            }
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !super::COMPENSATION_PARKED.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the compensation never reached its parked classification"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // The moved-aside version is now at the consumed path; a raw writer
        // lands a NEWER file at the registry path inside the window.
        std::fs::write(&bindings, theirs_after).expect("the raw writer lands inside the window");
        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = None;
        let error = worker.join().expect("the compensation joins");

        assert_eq!(
            std::fs::read(&bindings).expect("occupant intact").as_slice(),
            theirs_after,
            "the newer occupant at the registry path is never overwritten by the put-back"
        );
        let text = error.to_string();
        assert!(
            text.contains("a newer file appeared at the registry path during compensation"),
            "the error says the occupant was preserved: {error}"
        );
        assert!(
            text.contains("the version compensation moved aside is preserved at "),
            "the error names the preserved moved-aside copy: {error}"
        );
        let consumed = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().contains("mcpstore-consumed"))
            .expect("the moved-aside copy stays on disk");
        assert_eq!(
            std::fs::read(&consumed).expect("moved-aside intact").as_slice(),
            theirs_before,
            "the moved-aside version is preserved with its exact bytes"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Dashi round-15, disposition truthfulness: when the backup file was
    /// moved away by an external actor, the Vanished-arm recovery note must
    /// NOT claim the pre-commit registry "is preserved at" that absent path
    /// — the bytes are re-materialized at a fresh exclusive name and THAT
    /// path (a real file with the real bytes) is what the note pins.
    #[test]
    fn the_preserve_note_names_a_path_that_actually_holds_the_bytes() {
        let ledger_error = || {
            mcpstore::Error::new(mcpstore::FailureCode::Internal, "ledger save failed")
        };
        let dir = std::env::temp_dir().join(format!(
            "rr16-note-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let pre = b"{\"pre\":1}" as &[u8];
        let ours = b"{\"ours\":2}" as &[u8];
        let backup = dir.join("client-agents.note.mcpstore-backup");
        let claim = super::claim_backup_file(&backup, pre, 0o600).expect("claim the backup");
        std::fs::remove_file(&backup).expect("an external actor moves the backup away");

        // The registry path is absent: the Vanished arm runs and must name a
        // recovery path that actually holds the bytes.
        let error = super::restore_binding_registry(
            &bindings,
            Some(claim),
            Some(ours),
            ledger_error(),
        );
        let text = error.to_string();
        assert!(
            text.contains("vanished during compensation"),
            "the independent deletion is respected: {error}"
        );
        let marker = "preserved at ";
        let tail = text.rsplit(marker).next().expect("the recovery note").trim();
        let preserved = std::path::PathBuf::from(pinned_recovery_path(tail));
        assert!(
            preserved.exists(),
            "the recovery note names a path that EXISTS: {text}"
        );
        assert_eq!(
            std::fs::read(&preserved).expect("the named recovery file").as_slice(),
            pre,
            "the named recovery path holds the true pre-commit bytes"
        );
        assert!(
            !backup.exists(),
            "the original backup path stays absent — never claimed as preserved"
        );
        assert!(
            text.contains("is gone"),
            "the note says why the original path was not named: {text}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Explicit recovery from a failed commit's first-reported preserved
    /// path: once the obstacle is cleared, the named copy installs onto the
    /// (absent) registry path with the no-replace install, is consumed on
    /// success, is REFUSED over a live registry, and a garbage copy is
    /// refused without installing anything.
    #[test]
    fn an_explicit_recovery_installs_the_named_preserved_copy() {
        let dir = std::env::temp_dir().join(format!(
            "rr16-recover-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let preserved = dir.join("client-agents.saved.mcpstore-backup");
        let pre = br#"{"bindings":{"alpha":{"agent_id":"alpha","created_at_unix_ms":1}}}"#;
        std::fs::write(&preserved, pre).expect("the preserved copy");

        super::restore_preserved_client_registry(&bindings, &preserved)
            .expect("the explicit recovery installs the named copy");
        assert_eq!(
            std::fs::read(&bindings).expect("registry restored").as_slice(),
            pre,
            "the explicit recovery lands the named bytes"
        );
        assert!(
            !preserved.exists(),
            "the named copy is consumed by the recovery"
        );

        // Occupied: a live registry is never overwritten by the recovery.
        std::fs::write(&preserved, pre).expect("re-create the copy");
        let live = br#"{"bindings":{"live":{"agent_id":"live","created_at_unix_ms":2}}}"#;
        std::fs::write(&bindings, live).expect("a live registry");
        let error = super::restore_preserved_client_registry(&bindings, &preserved)
            .expect_err("a live registry refuses the recovery");
        assert_eq!(
            error.code(),
            mcpstore::FailureCode::ConfigConflict,
            "the occupied refusal is a conflict: {error}"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("live intact").as_slice(),
            live,
            "the live registry is untouched by the refused recovery"
        );
        assert_eq!(
            std::fs::read(&preserved).expect("copy intact").as_slice(),
            pre,
            "the named copy survives the refusal"
        );

        // Garbage: a copy that is not a registry is never installed.
        let garbage = dir.join("client-agents.garbage.mcpstore-backup");
        std::fs::write(&garbage, b"not a registry").expect("the garbage copy");
        let other = dir.join("client-agents.other.json");
        let error = super::restore_preserved_client_registry(&other, &garbage)
            .expect_err("a garbage copy refuses the recovery");
        assert!(
            error.to_string().contains("not a valid binding registry"),
            "the refusal names the reason: {error}"
        );
        assert!(!other.exists(), "nothing was installed from garbage");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The commit's cleanup ownership: a claim whose post-claim work failed
    /// removes ONLY the file it can prove is its own. The writer hook makes
    /// the post-claim failure deterministic; the closure reassigns the path
    /// to a foreign file first, so a cleanup that unlinks by path alone
    /// destroys the successor instead of reporting it.
    #[test]
    #[cfg(unix)]
    fn a_reassigned_claim_path_is_never_unlinked() {
        let dir = std::env::temp_dir().join(format!(
            "rr01-claim-reassign-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let registry = dir.join("client-agents.json");
        std::fs::write(&registry, b"{}").expect("seed the registry");
        let backup = dir.join("client-agents.claim.mcpstore-backup");
        const FOREIGN: &[u8] = b"{\"successor\":true}";

        let error = super::claim_backup_file_with_writer(
            &backup,
            |_file| {
                // The path is reassigned right after the claim, before the
                // (failing) post-claim work and the cleanup run.
                let _ = std::fs::remove_file(&backup);
                std::fs::write(&backup, FOREIGN).expect("plant the successor file");
                Err(std::io::Error::other("injected post-claim failure"))
            },
            |file| super::remove_claimed_file(file, &backup, "backup", None),
        )
        .expect_err("the injected failure fails the claim");
        let text = error.to_string();
        assert!(
            text.contains("injected post-claim failure"),
            "the original failure must surface: {error}"
        );
        assert!(
            text.contains("reassigned to another file"),
            "the cleanup must report the reassignment: {error}"
        );
        assert!(
            text.contains("NOT removed"),
            "the cleanup must say it left the successor alone: {error}"
        );
        assert_eq!(
            std::fs::read(&backup).expect("successor intact").as_slice(),
            FOREIGN,
            "the successor's bytes survive this attempt's cleanup"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A claimed file whose path still holds THIS attempt's inode is removed
    /// on post-claim failure, and the removal outcome is part of the error —
    /// never a silent `.ok()`.
    #[test]
    fn a_failed_claim_write_removes_only_its_own_claim_file() {
        let dir = std::env::temp_dir().join(format!(
            "rr01-claim-own-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let registry = dir.join("client-agents.json");
        std::fs::write(&registry, b"{}").expect("seed the registry");
        let backup = dir.join("client-agents.claim.mcpstore-backup");

        let error = super::claim_backup_file_with_writer(
            &backup,
            |_file| Err(std::io::Error::other("injected post-claim failure")),
            |file| super::remove_claimed_file(file, &backup, "backup", None),
        )
        .expect_err("the injected failure fails the claim");
        assert!(
            error.to_string().contains("was removed"),
            "the cleanup disposition must be part of the error: {error}"
        );
        assert!(
            !backup.exists(),
            "this attempt's own claim file is removed by its cleanup"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A cleanup that cannot run (frozen parent directory) is REPORTED with
    /// the underlying error and the file's fate — never swallowed: an
    /// undeclared empty claim file must not be left behind silently.
    #[cfg(unix)]
    #[test]
    fn a_failed_claim_cleanup_is_reported_not_swallowed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "rr01-claim-freeze-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let registry = dir.join("client-agents.json");
        std::fs::write(&registry, b"{}").expect("seed the registry");
        let backup = dir.join("client-agents.claim.mcpstore-backup");

        let error = super::claim_backup_file_with_writer(
            &backup,
            |_file| {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
                    .expect("freeze the fixture dir");
                Err(std::io::Error::other("injected post-claim failure"))
            },
            |file| super::remove_claimed_file(file, &backup, "backup", None),
        )
        .expect_err("the injected failure fails the claim");
        let text = error.to_string();
        assert!(
            text.contains("removing the claimed backup"),
            "the failed removal must be reported: {error}"
        );
        assert!(
            text.contains("still on disk"),
            "the error must say the claim file is still there: {error}"
        );
        assert!(backup.exists(), "the claim file survives the failed cleanup");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("unfreeze the fixture dir");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Eight exhausted candidates: the exhaustion error names the reason,
    /// every planted occupier keeps its exact bytes (their final state is
    /// the occupier's terminal state), the registry is untouched and no
    /// ledger entry is written. Clearing any planted name (the retired
    /// replace-on-collision behavior) makes this red.
    #[test]
    fn backup_exhaustion_reports_the_reason_and_spares_the_occupiers() {
        mcpstore::agents::registry::install_for_tests();
        let dir = std::env::temp_dir().join(format!(
            "rr01-exhaust-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
            config_path: Some(dir.join("mcp.json").display().to_string()),
            store: Some(mcpstore::JsonStoreConfig::memory()),
            ..mcpstore::StoreOptions::default()
        })
        .expect("memory store");
        let state = state_for_store(store);
        let ledger = wired_state_path(&*state);
        let bindings = ledger.with_file_name("client-agents.json");
        // The client has NO binding yet, so the commit really needs its
        // write — and therefore its backup — for the exhaustion to bite.
        let seeded = br#"{"bindings":{"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#;
        std::fs::write(&bindings, seeded).expect("seed the binding registry");
        // Pin the candidate name for the BACKUP purpose so every attempt
        // lands on ONE planted file: the loop burns all eight tries against
        // the same occupied name.
        super::PINNED_BACKUP_SUFFIX
            .lock()
            .expect("pin mutex")
            .push((
                (bindings.clone(), "mcpstore-backup".to_string()),
                "pinned-candidate".to_string(),
            ));
        // The pin replaces the extension WHOLE, so the occupier must sit at
        // exactly the pinned name — that is the collision.
        let planted = bindings.with_extension("pinned-candidate");
        const PRIOR: &[u8] = b"{\"pinned\":true}";
        std::fs::write(&planted, PRIOR).expect("plant the occupant");

        let activation = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async { set_activation(&state, "detected-only", true).await });
        super::PINNED_BACKUP_SUFFIX
            .lock()
            .expect("pin mutex")
            .retain(|(key, _)| !(key.0.as_path() == bindings && key.1 == "mcpstore-backup"));
        let error = activation.expect_err("every occupied candidate exhausts the preparation");
        assert!(
            error.to_string().contains("every candidate backup name stayed occupied"),
            "the exhaustion error must name the reason: {error}"
        );
        assert_eq!(
            std::fs::read(&planted).expect("occupier intact").as_slice(),
            PRIOR,
            "the occupier's bytes are the terminal state: never cleared"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry intact").as_slice(),
            &seeded[..],
            "the registry is untouched by the exhausted preparation"
        );
        assert!(!ledger.exists(), "no ledger entry is written");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-8: a pin scoped to ONE purpose never hijacks the other
    /// purpose's candidates. A backup-purpose pin leaves the
    /// consumed-version claim on fresh names — the retired single-slot seam
    /// let any pin hijack every candidate of the same registry path.
    #[test]
    fn a_backup_pin_never_hijacks_the_consumed_name_candidates() {
        let dir = std::env::temp_dir().join(format!(
            "rr17-pin-scope-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        super::PINNED_BACKUP_SUFFIX
            .lock()
            .expect("pin mutex")
            .push((
                (bindings.clone(), "mcpstore-backup".to_string()),
                "pinned-backup".to_string(),
            ));
        let claimed = super::claim_consumed_path(&bindings).expect("the consumed claim");
        super::PINNED_BACKUP_SUFFIX
            .lock()
            .expect("pin mutex")
            .retain(|(key, _)| !(key.0.as_path() == bindings && key.1 == "mcpstore-backup"));
        assert!(
            !claimed
                .0
                .to_string_lossy()
                .contains("pinned-backup"),
            "the consumed claim ignores the backup-purpose pin: {}",
            claimed.0.display()
        );
        assert!(
            claimed.1.is_some(),
            "the consumed candidate comes with its exclusive claim handle"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-6: while the commit is parked inside its LEDGER save,
    /// the registry lock is still HELD — a competing writer's try reports
    /// the lock as taken, and it is free again only after the commit
    /// settles. The retired shapes released the lock before the ledger and
    /// re-acquired it later; this probe catches the vacated lock.
    #[test]
    #[cfg(unix)]
    fn the_commit_holds_the_registry_lock_through_the_ledger_save() {
        let dir = std::env::temp_dir().join(format!(
            "rr17-scope-ledger-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let ledger = dir.join("ledger.json");
        // A binding that differs from the client id forces a real write —
        // the commit sequence with its backup and its registry save.
        std::fs::write(
            &bindings,
            br#"{"bindings":{"alpha":{"agent_id":"legacy-scope","created_at_unix_ms":1}}}"#,
        )
        .expect("seed the binding registry");
        let c_path = std::ffi::CString::new(ledger.as_os_str().as_encoded_bytes())
            .expect("fifo path");
        unsafe {
            assert_eq!(libc::mkfifo(c_path.as_ptr(), 0o600), 0, "mkfifo succeeds");
        }
        let worker = std::thread::spawn({
            let bindings = bindings.clone();
            let ledger = ledger.clone();
            move || super::bind_client_entry(&bindings, &ledger, "alpha")
        });
        // Rendezvous: the non-blocking writer open retries until the
        // commit's ledger read actually parks on the fifo.
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut fifo = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&ledger)
            {
                Ok(file) => break file,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the commit never reached its ledger read within 5s"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => panic!("open the ledger fifo for writing: {error}"),
            }
        };
        // THE PROBE: parked inside the ledger save, the commit still holds
        // the registry lock.
        match mcpstore::client_agent::try_lock_client_agent_registry(&bindings) {
            Ok(None) => {}
            Ok(Some(_)) => {
                panic!("the registry lock was vacated while the commit sat in its ledger save")
            }
            Err(error) => panic!("the lock probe failed: {error}"),
        }
        fifo.write_all(br#"{"entries":[]}"#)
            .expect("deliver the ledger payload");
        drop(fifo);
        let entry = worker
            .join()
            .expect("the commit joins")
            .expect("the commit lands once the ledger save unblocks");
        assert!(
            entry.client_id == "alpha",
            "the commit landed for the seeded client: {entry:?}"
        );
        // And the lock is free again only after the commit settles.
        match mcpstore::client_agent::try_lock_client_agent_registry(&bindings) {
            Ok(Some(_)) => {}
            Ok(None) => panic!("the registry lock is still held after the commit settled"),
            Err(error) => panic!("the release probe failed: {error}"),
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-6: while the commit is parked in its COMPENSATION (the
    /// ledger save failed and the pre-commit registry is being restored),
    /// the registry lock is still HELD — the shape that releases before
    /// compensating lets a competing writer commit into the restore.
    #[test]
    fn the_commit_holds_the_registry_lock_through_the_compensation() {
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        use std::sync::atomic::Ordering;
        let dir = std::env::temp_dir().join(format!(
            "rr17-scope-comp-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let ledger = dir.join("ledger.json");
        std::fs::write(&ledger, br#"{"entries":[]}"#).expect("seed the ledger");
        std::fs::write(
            &bindings,
            br#"{"bindings":{"alpha":{"agent_id":"legacy-scope","created_at_unix_ms":1}}}"#,
        )
        .expect("seed the binding registry");
        // The ledger save fails at its temp path, sending the commit into
        // its compensation, which parks on the hold seam.
        std::fs::create_dir_all(ledger.with_extension("mcpstore-tmp"))
            .expect("poison the ledger temp");
        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = Some(bindings.clone());
        let worker = std::thread::spawn({
            let bindings = bindings.clone();
            let ledger = ledger.clone();
            move || super::bind_client_entry(&bindings, &ledger, "alpha")
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !super::COMPENSATION_PARKED.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the commit never reached its parked compensation"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // THE PROBE: parked in the compensation, the commit still holds the
        // registry lock.
        match mcpstore::client_agent::try_lock_client_agent_registry(&bindings) {
            Ok(None) => {}
            Ok(Some(_)) => {
                panic!("the registry lock was vacated while the commit sat in its compensation")
            }
            Err(error) => panic!("the lock probe failed: {error}"),
        }
        *super::HOLD_COMPENSATION.lock().expect("hold mutex") = None;
        let error = worker
            .join()
            .expect("the commit joins")
            .expect_err("the poisoned ledger save fails the commit");
        assert!(
            error.to_string().contains("Failed to save"),
            "the commit failed at its ledger save: {error}"
        );
        match mcpstore::client_agent::try_lock_client_agent_registry(&bindings) {
            Ok(Some(_)) => {}
            Ok(None) => panic!("the registry lock is still held after the compensation"),
            Err(error) => panic!("the release probe failed: {error}"),
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Round-17, R17-6: while the commit is parked BETWEEN its registry
    /// write and its ledger save, the registry lock is still HELD — the two
    /// shapes that release-and-reacquire around the write (entry release, or
    /// save-only holding) vacate the lock exactly here.
    #[test]
    fn the_commit_holds_the_registry_lock_between_write_and_ledger_save() {
        let _seam = super::SEAM_WINDOW.lock().expect("seam lock");
        use std::sync::atomic::Ordering;
        let dir = std::env::temp_dir().join(format!(
            "rr17-scope-presave-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let ledger = dir.join("ledger.json");
        std::fs::write(&ledger, br#"{"entries":[]}"#).expect("seed the ledger");
        std::fs::write(
            &bindings,
            br#"{"bindings":{"alpha":{"agent_id":"legacy-scope","created_at_unix_ms":1}}}"#,
        )
        .expect("seed the binding registry");
        *super::HOLD_BEFORE_SAVE.lock().expect("hold mutex") = Some(bindings.clone());
        let worker = std::thread::spawn({
            let bindings = bindings.clone();
            let ledger = ledger.clone();
            move || super::bind_client_entry(&bindings, &ledger, "alpha")
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !super::BEFORE_SAVE_PARKED.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the commit never reached its pre-save park"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // THE PROBE: parked between the registry write and the ledger save,
        // the commit still holds the registry lock.
        match mcpstore::client_agent::try_lock_client_agent_registry(&bindings) {
            Ok(None) => {}
            Ok(Some(_)) => panic!(
                "the registry lock was vacated between the registry write and the ledger save"
            ),
            Err(error) => panic!("the lock probe failed: {error}"),
        }
        *super::HOLD_BEFORE_SAVE.lock().expect("hold mutex") = None;
        let entry = worker
            .join()
            .expect("the commit joins")
            .expect("the commit lands once unparked");
        assert!(
            entry.client_id == "alpha",
            "the commit landed for the seeded client: {entry:?}"
        );
        match mcpstore::client_agent::try_lock_client_agent_registry(&bindings) {
            Ok(Some(_)) => {}
            Ok(None) => panic!("the registry lock is still held after the commit settled"),
            Err(error) => panic!("the release probe failed: {error}"),
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// Cross-process serialization, proven against a REAL second process:
    /// this parent holds the registry writer lock while a child process runs
    /// a full activation commit. The child's report records how long it
    /// waited for the lock — a commit that did not serialize would finish in
    /// milliseconds while the parent still holds the lock for over a second.
    /// The parent's hold is verified LIVE: throughout it, the child must have
    /// produced nothing (no ledger, no wait report — it is blocked at the
    /// lock, before any step of its commit). After the release the terminal
    /// state is verified: the child's whole-table write landed ON TOP of the
    /// seed it read after waiting (the parent's entry carried, not lost),
    /// the ledger wired, and no backup/consumed/tmp debris left.
    #[test]
    fn binding_commits_serialize_across_processes() {
        let dir = std::env::temp_dir().join(format!(
            "rr01-lock-xproc-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let ledger = dir.join("gateway-wired.json");
        let seeded = br#"{"bindings":{"other":{"agent_id":"other","created_at_unix_ms":7}}}"#;
        std::fs::write(&bindings, seeded).expect("seed a wrong binding so the child really writes");
        let report = dir.join("lock-probe-report.json");

        let _held =
            mcpstore::client_agent::lock_client_agent_registry(&bindings).expect("parent holds");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "commands::api::client::tests::runs_the_lock_serialization_probe",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MCPSTORE_LOCK_PROBE_CHILD", "1")
            .env("MCPSTORE_LOCK_PROBE_DIR", &dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn the lock probe child");
        // LIVE hold invariants: for the whole parent hold, the child must
        // have committed NOTHING — no ledger, no report. A commit that did
        // not serialize would produce its ledger within milliseconds.
        for _ in 0..12 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(
                !ledger.exists() && !report.exists(),
                "the child must produce nothing while the parent holds the lock"
            );
            let registry = std::fs::read(&bindings).expect("registry readable");
            assert_eq!(
                registry, seeded,
                "the registry must stay the parent's seed while the lock is held"
            );
        }
        drop(_held);

        // Bounded wait with an independent watchdog: a child that hangs must
        // fail the test loudly after 15s, not hang the suite forever.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let status = loop {
            match child.try_wait().expect("poll the lock probe child") {
                Some(status) => break status,
                None => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!("the lock probe child never finished within 15s");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        };
        assert!(
            status.success(),
            "the child must commit cleanly once the lock frees: {status}"
        );
        let waited_ms: u64 = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(&report).expect("the child must leave its wait report"),
        )
        .expect("parse the report")["waited_ms"]
            .as_u64()
            .expect("waited_ms is a number");
        assert!(
            waited_ms >= 800,
            "the child must have BLOCKED on the parent's hold (waited {waited_ms}ms; a non-serializing commit returns in milliseconds)"
        );
        // The child's commit landed, on top of the seed it saw AFTER waiting:
        // its whole-table write carries the parent's unrelated entry.
        let registry: mcpstore::client_agent::ClientAgentRegistry =
            serde_json::from_slice(&std::fs::read(&bindings).expect("registry present"))
                .expect("parse the committed registry");
        assert_eq!(
            registry.bindings["detected-only"].agent_id,
            "detected-only",
            "the child's binding write landed"
        );
        assert!(
            registry.bindings.contains_key("other"),
            "the child's whole-table write carried the seed's unrelated entry"
        );
        assert!(ledger.exists(), "the child wired the ledger");
        let debris: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                let name = path.to_string_lossy();
                name.contains("mcpstore-backup")
                    || name.contains("mcpstore-consumed")
                    || name.contains("mcpstore-tmp")
            })
            .collect();
        assert!(
            debris.is_empty(),
            "a clean commit leaves no backup/consumed/tmp debris: {debris:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// The child half of `binding_commits_serialize_across_processes`:
    /// times its own wait for the writer lock, commits, and reports the wait.
    /// Outside the lock-probe child (the normal suite run) this is a no-op.
    #[test]
    fn runs_the_lock_serialization_probe() {
        if std::env::var("MCPSTORE_LOCK_PROBE_CHILD").is_err() {
            return; // parent-only spawn target
        }
        let dir = std::path::PathBuf::from(
            std::env::var("MCPSTORE_LOCK_PROBE_DIR").expect("probe dir env"),
        );
        let bindings = dir.join("client-agents.json");
        let ledger = dir.join("gateway-wired.json");
        let started = std::time::Instant::now();
        super::bind_client_entry(&bindings, &ledger, "detected-only")
            .expect("the child commits once the parent's lock frees");
        let waited_ms = started.elapsed().as_millis() as u64;
        std::fs::write(
            dir.join("lock-probe-report.json"),
            serde_json::json!({ "waited_ms": waited_ms }).to_string(),
        )
        .expect("write the wait report");
    }

    /// The no-write plan still commits a ledger entry against the version it
    /// planned from: a raw writer (out of protocol, bypassing the registry
    /// lock) that moves the file between the snapshot and the ledger op
    /// makes the whole commit refuse with ConfigConflict — the ledger is
    /// never wired against a stale snapshot, and the writer's version stays
    /// exactly as committed.
    #[test]
    fn a_no_change_commit_refuses_when_the_registry_version_drifted() {
        let dir = std::env::temp_dir().join(format!(
            "rr01-nomod-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let ledger = dir.join("gateway-wired.json");
        let seeded = br#"{
  "bindings": {
    "detected-only": {
      "agent_id": "detected-only",
      "created_at_unix_ms": 42
    },
    "unrelated": {
      "agent_id": "unrelated",
      "created_at_unix_ms": 7
    }
  }
}"#;
        std::fs::write(&bindings, seeded).expect("seed the correct binding");
        // A raw writer's version lands BETWEEN this commit's snapshot and
        // its verify read (the seam the protocol exists to close).
        let drifted = br#"{"bindings":{"unrelated":{"agent_id":"unrelated","created_at_unix_ms":9}}}"#;
        super::RAW_WRITER_LANDS
            .lock()
            .expect("raw writer mutex")
            .push((bindings.clone(), drifted.to_vec()));
        let error = super::bind_client_entry(&bindings, &ledger, "detected-only")
            .expect_err("the drifted registry refuses the no-change commit");
        super::disarm_raw_writer_seam(&bindings);
        assert_eq!(
            error.code(),
            mcpstore::FailureCode::ConfigConflict,
            "the drift must refuse as a conflict: {error}"
        );
        assert!(
            error.to_string().contains("changed on disk"),
            "the error must name the drift: {error}"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry intact").as_slice(),
            &drifted[..],
            "the raw writer's version is untouched by the refusal"
        );
        assert!(!ledger.exists(), "the ledger must not be wired");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Same drift, write-planned commit: a raw writer's version lands
    /// between the snapshot and the verify read of a commit that WILL write.
    /// The commit must refuse before writing anything, discard its unused
    /// backup with the disposition in the error, leave the raw writer's
    /// bytes live and the ledger unwired.
    #[test]
    fn a_write_planned_commit_refuses_when_the_registry_version_drifted() {
        let dir = std::env::temp_dir().join(format!(
            "rr01-nomod-write-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bindings = dir.join("client-agents.json");
        let ledger = dir.join("gateway-wired.json");
        let seeded = br#"{"bindings":{"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#;
        std::fs::write(&bindings, seeded).expect("seed a WRONG binding: the commit plans a write");
        let drifted = br#"{"bindings":{"intruder":{"agent_id":"intruder","created_at_unix_ms":11}}}"#;
        super::RAW_WRITER_LANDS
            .lock()
            .expect("raw writer mutex")
            .push((bindings.clone(), drifted.to_vec()));
        let error = super::bind_client_entry(&bindings, &ledger, "detected-only")
            .expect_err("the drifted registry refuses the write-planned commit");
        super::disarm_raw_writer_seam(&bindings);
        assert_eq!(
            error.code(),
            mcpstore::FailureCode::ConfigConflict,
            "the drift must refuse as a conflict: {error}"
        );
        assert!(
            error.to_string().contains("changed on disk"),
            "the error must name the drift: {error}"
        );
        assert!(
            error.to_string().contains("the commit's unused backup")
                && error.to_string().contains("was removed"),
            "the error must report the discarded backup: {error}"
        );
        assert_eq!(
            std::fs::read(&bindings).expect("registry intact").as_slice(),
            &drifted[..],
            "the raw writer's version is untouched by the refusal"
        );
        assert!(!ledger.exists(), "the ledger must not be wired");
        let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext.to_string_lossy().contains("mcpstore-backup"))
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "the refused commit's backup is discarded: {leftovers:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// The already-ledgered SAME-client success cell for the zero-backup
    /// guarantee: a correct binding for a client whose ledger entry already
    /// exists commits successfully, touches no backup, and leaves the
    /// registry's bytes and file identity exactly as they were.
    #[test]
    fn a_zero_backup_activation_succeeds_for_an_already_ledgered_client() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        mcpstore::agents::registry::install_for_tests();
        let dir = std::env::temp_dir().join(format!(
            "rr01-zero-backup-hit-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
            config_path: Some(dir.join("mcp.json").display().to_string()),
            store: Some(mcpstore::JsonStoreConfig::memory()),
            ..mcpstore::StoreOptions::default()
        })
        .expect("memory store");
        let state = state_for_store(store);
        let ledger = wired_state_path(&*state);
        let bindings = ledger.with_file_name("client-agents.json");
        let seeded = br#"{"bindings":{"detected-only":{"agent_id":"detected-only","created_at_unix_ms":42}}}"#;
        std::fs::write(&bindings, seeded).expect("seed the correct binding");
        std::fs::write(
            &ledger,
            br#"{"entries":[{"client_id":"detected-only","applied_at_unix_ms":7,"expose":null}]}"#,
        )
        .expect("seed the ledger with the same client");
        #[cfg(unix)]
        let before = std::fs::metadata(&bindings).expect("registry metadata");

        let wired = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async { set_activation(&state, "detected-only", true).await });
        wired.expect("the already-ledgered client activates cleanly");
        // The file-identity assert is unix-only (inode); the guarantee
        // itself — no rewrite, no backup — holds everywhere.
        #[cfg(unix)]
        {
            let after = std::fs::metadata(&bindings).expect("registry metadata after");
            assert_eq!(
                after.ino(),
                before.ino(),
                "a no-write commit keeps the registry's file identity"
            );
        }
        assert_eq!(
            std::fs::read(&bindings).expect("registry present").as_slice(),
            &seeded[..],
            "the registry keeps its exact bytes"
        );
        let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext.to_string_lossy().ends_with("mcpstore-backup"))
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "a zero-backup success must not leave any backup: {leftovers:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// P1: the commit must not plan, back up and write from different reads.
    /// A FIFO parked at the registry path holds the snapshot read open; an
    /// independent writer commits a legal new version onto the path while
    /// that read is in flight, and the FIFO then delivers the STALE bytes.
    /// The commit must refuse: the writer's version stays on disk, nothing is
    /// written, and no backup is left behind. A commit that still plans from
    /// a fresh read (or writes over the writer's version) destroys the
    /// `fresh` bytes and turns this red.
    #[cfg(unix)]
    #[test]
    fn a_snapshot_stale_after_a_concurrent_commit_is_refused_not_written() {
        use std::io::Write as _;

        mcpstore::agents::registry::install_for_tests();
        let dir = std::env::temp_dir().join(format!(
            "rr01-fifo-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
            config_path: Some(dir.join("mcp.json").display().to_string()),
            store: Some(mcpstore::JsonStoreConfig::memory()),
            ..mcpstore::StoreOptions::default()
        })
        .expect("memory store");
        let state = state_for_store(store);
        let ledger = wired_state_path(&*state);
        let bindings = ledger.with_file_name("client-agents.json");
        // The stale pre-commit version the FIFO delivers.
        let stale = br#"{"bindings":{"detected-only":{"agent_id":"custom-scope","created_at_unix_ms":42},"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#;
        // The legal version the independent writer commits meanwhile.
        let fresh = br#"{"bindings":{"detected-only":{"agent_id":"detected-only","created_at_unix_ms":42},"unrelated":{"agent_id":"unrelated","created_at_unix_ms":9}}}"#;

        let c_path = std::ffi::CString::new(bindings.as_os_str().as_encoded_bytes())
            .expect("fifo path");
        unsafe {
            assert_eq!(libc::mkfifo(c_path.as_ptr(), 0o600), 0, "mkfifo succeeds");
        }
        // The activation's snapshot read blocks until this write end opens —
        // and this open blocks until the reader opens: the pair synchronizes.
        let st = std::sync::Arc::clone(&state);
        let activation = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async { set_activation(&st, "detected-only", true).await })
        });
        // Bounded rendezvous: the non-blocking open retries until the
        // activation's snapshot read actually parks on the fifo — and the
        // deadline turns a regression that kills the activation early into a
        // fast, loud failure instead of an endless writer-side block.
        use std::os::unix::fs::OpenOptionsExt as _;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut fifo = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&bindings)
            {
                Ok(file) => break file,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    if std::time::Instant::now() >= deadline {
                        panic!("the activation never reached the snapshot read within 5s");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => panic!("open the fifo for writing: {error}"),
            }
        };
        // The writer's version lands on the REAL path while the snapshot
        // read is still in flight (the held fd keeps the fifo alive).
        let staged = dir.join("staged-registry.json");
        std::fs::write(&staged, fresh).expect("stage the writer's version");
        std::fs::rename(&staged, &bindings)
            .expect("the writer's version replaces the fifo at the path");
        // Only then deliver the stale bytes and EOF.
        fifo.write_all(stale).expect("deliver the stale snapshot");
        drop(fifo);

        let error = activation
            .join()
            .expect("activation thread joins")
            .expect_err("the stale snapshot must refuse the commit");
        assert!(
            error
                .to_string()
                .contains("changed on disk while the commit was being prepared"),
            "the commit must refuse a snapshot that no longer matches the file: {error}"
        );
        assert_eq!(
            error.code(),
            mcpstore::FailureCode::ConfigConflict,
            "the refusal is a conflict, not an internal failure: {error}"
        );
        assert_eq!(
            std::fs::read(&bindings)
                .expect("the writer's version survives")
                .as_slice(),
            &fresh[..],
            "the independent writer's committed version is untouched"
        );
        let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext.to_string_lossy().ends_with("mcpstore-backup"))
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "a refused commit leaves no backup behind: {leftovers:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// P2: an already-correct binding needs NO backup. The fixture directory
    /// is frozen read-only, so an extra backup attempt (a "safety" regression
    /// behind the `None` plan) fails loudly with its own error while the
    /// ledger error still surfaces from the poisoned temp path; the surfaced
    /// error must equal a direct ledger call's error verbatim, and no backup
    /// file may exist afterwards.
    #[cfg(unix)]
    #[test]
    fn an_unchanged_binding_attempts_no_backup_even_when_the_directory_forbids_it() {
        use std::os::unix::fs::PermissionsExt;

        mcpstore::agents::registry::install_for_tests();
        let dir = std::env::temp_dir().join(format!(
            "rr01-no-backup-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
            config_path: Some(dir.join("mcp.json").display().to_string()),
            store: Some(mcpstore::JsonStoreConfig::memory()),
            ..mcpstore::StoreOptions::default()
        })
        .expect("memory store");
        let state = state_for_store(store);
        let ledger = wired_state_path(&*state);
        let bindings = ledger.with_file_name("client-agents.json");
        // Both cells at once: the ledger already exists, and its save fails.
        let ledger_seed = br#"{"entries":[{"client_id":"ledger-other","applied_at_unix_ms":7,"expose":null}]}"#;
        std::fs::write(&ledger, ledger_seed).expect("seed the ledger");
        let seeded = br#"{"bindings":{"detected-only":{"agent_id":"detected-only","created_at_unix_ms":42}}}"#;
        std::fs::write(&bindings, seeded).expect("seed the correct binding");
        std::fs::create_dir_all(ledger.with_extension("mcpstore-tmp"))
            .expect("poison the ledger temp");
        // The writer lock file pre-exists: the frozen dir must obstruct a
        // would-be backup claim, not the lock acquisition this no-change
        // commit legitimately needs.
        std::fs::write(bindings.with_extension("mcpstore-lock"), b"")
            .expect("pre-create the registry lock file");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("freeze the fixture dir");

        let expected = mcpstore::client_wire::wire_gateway("detected-only", &ledger)
            .expect_err("the direct ledger call fails under the same obstruction");
        let activation = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async { set_activation(&state, "detected-only", true).await });
        let error = activation.expect_err("the poisoned ledger write fails the activation");
        assert_eq!(
            error.code(),
            expected.code(),
            "the no-change activation keeps the ledger error's code: {error}"
        );
        assert_eq!(
            error.to_string(),
            expected.to_string(),
            "the no-change activation surfaces the bare ledger error verbatim — an extra backup attempt would fail with its own error: {error}"
        );

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("unfreeze the fixture dir");
        let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
            .expect("list the fixture dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext.to_string_lossy().ends_with("mcpstore-backup"))
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "a no-change commit must not create any backup: {leftovers:?}"
        );
        assert_eq!(
            std::fs::read(&ledger).expect("ledger intact").as_slice(),
            &ledger_seed[..],
            "the existing ledger survives untouched"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// P2: creation modes pass through the umask; the original permission
    /// bits must be set explicitly on the owned file, so a save failure
    /// restores the exact file identity for ANY original mode. The real
    /// assertions run in a child process with a pinned umask (0022 / 0077),
    /// so the suite's ambient umask can never mask the failure.
    #[test]
    #[cfg(unix)]
    fn backup_and_swap_back_preserve_any_original_mode_under_umask() {
        if std::env::var("MCPSTORE_UMASK_PROBE_CHILD").is_ok() {
            return; // the pinned child below does the real work
        }
        for umask in ["022", "077"] {
            let exe = std::env::current_exe().expect("test binary");
            let status = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "commands::api::client::tests::runs_the_umask_pinned_mode_probe",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("MCPSTORE_UMASK_PROBE_CHILD", "1")
                .env("MCPSTORE_PROBE_UMASK", umask)
                .status()
                .expect("spawn the pinned-umask child");
            assert!(
                status.success(),
                "the umask {umask} child must preserve every original mode: {status}"
            );
        }
    }

    /// The child half of `backup_and_swap_back_preserve_any_original_mode_under_umask`:
    /// runs alone in its own process with the pinned umask and drives one
    /// real failing activation per original mode, asserting the restored
    /// mode. Outside the pinned child (the normal suite run) this is a
    /// no-op.
    #[cfg(unix)]
    #[test]
    fn runs_the_umask_pinned_mode_probe() {
        use std::os::unix::fs::PermissionsExt;
        let Ok(umask) = std::env::var("MCPSTORE_PROBE_UMASK") else {
            return; // parent-only spawn target
        };
        if std::env::var("MCPSTORE_UMASK_PROBE_CHILD").is_err() {
            return; // never pin the umask in the shared suite process
        }
        let umask_bits = u32::from_str_radix(&umask, 8).expect("octal umask");
        unsafe { libc::umask(umask_bits as libc::mode_t) };
        // Without the registry the plugin lookup short-circuits set_activation
        // before any binding work — every assertion below would pass against
        // the untouched seed.
        mcpstore::agents::registry::install_for_tests();

        for mode in [0o640, 0o644, 0o660] {
            let dir = std::env::temp_dir().join(format!(
                "rr01-umask-{mode:o}-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
                config_path: Some(dir.join("mcp.json").display().to_string()),
                store: Some(mcpstore::JsonStoreConfig::memory()),
                ..mcpstore::StoreOptions::default()
            })
            .expect("memory store");
            let state = state_for_store(store);
            let ledger = wired_state_path(&*state);
            let bindings = ledger.with_file_name("client-agents.json");
            let seeded = br#"{"bindings":{"detected-only":{"agent_id":"custom-scope","created_at_unix_ms":42},"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#;
            std::fs::write(&bindings, seeded).expect("seed the binding registry");
            std::fs::set_permissions(&bindings, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .expect("seed the original mode");
            std::fs::create_dir_all(ledger.with_extension("mcpstore-tmp"))
                .expect("poison the ledger temp");

            let activation = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async { set_activation(&state, "detected-only", true).await });
            activation.expect_err("the poisoned ledger write fails the activation");
            assert_eq!(
                std::fs::read(&bindings).expect("registry present").as_slice(),
                &seeded[..],
                "the swap-back restores the original bytes (mode {mode:o}, umask {umask})"
            );
            assert_eq!(
                std::fs::metadata(&bindings)
                    .expect("registry metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                mode,
                "the swap-back restores mode {mode:o} under the pinned umask {umask}"
            );
            std::fs::remove_dir_all(dir).ok();
        }
    }

    /// P1: a swap-back that failed KEEPS its backup as the only copy of the
    /// old registry, and the next activation — with its own commit and its
    /// own unique backup — must neither overwrite nor clean up that file.
    /// Both failing activations run through the real `set_activation` entry,
    /// and the second one starts from the FIRST commit's registry content —
    /// distinguishable from the preserved backup's bytes — so a compensation
    /// that writes "this round's" snapshot into the preserved backup cannot
    /// pass unnoticed. The four commit shapes (same-name save failure, other
    /// client save failure, same-name success, other-client success) each
    /// consume or preserve exactly their own backup.
    #[cfg(unix)]
    #[test]
    fn a_preserved_backup_survives_the_next_activation() {
        use std::os::unix::fs::PermissionsExt;

        mcpstore::agents::registry::install_for_tests();
        let dir = std::env::temp_dir().join(format!(
            "rr01-preserve-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store = mcpstore::MCPStore::setup_with_options(mcpstore::StoreOptions {
            config_path: Some(dir.join("mcp.json").display().to_string()),
            store: Some(mcpstore::JsonStoreConfig::memory()),
            ..mcpstore::StoreOptions::default()
        })
        .expect("memory store");
        let state = state_for_store(store);
        let ledger = wired_state_path(&*state);
        let bindings = ledger.with_file_name("client-agents.json");
        let first = br#"{"bindings":{"detected-only":{"agent_id":"custom-scope","created_at_unix_ms":42},"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#;
        std::fs::write(&bindings, first).expect("seed the binding registry");
        std::fs::set_permissions(&bindings, PermissionsExt::from_mode(0o600))
            .expect("seed permissions");
        use std::io::Write as _;
        // A REAL failing activation whose swap-back fails too: the ledger is
        // a FIFO, so the activation parks inside the ledger read AFTER the
        // binding write landed; the fixture then poisons the ledger temp
        // path and freezes the parent directory, so the resumed save fails
        // (os error 21) and the swap-back's rename fails (os error 13) — the
        // backup survives with the pre-commit bytes, and the registry keeps
        // the committed version.
        let after_act1: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(Vec::new());
        let failing_activation = |state: &std::sync::Arc<_>, id: &str| {
            std::fs::remove_file(&ledger).ok();
            let c_path =
                std::ffi::CString::new(ledger.as_os_str().as_encoded_bytes()).expect("fifo path");
            unsafe {
                assert_eq!(libc::mkfifo(c_path.as_ptr(), 0o600), 0, "mkfifo succeeds");
            }
            let handle = std::thread::spawn({
                let state = std::sync::Arc::clone(state);
                let id = id.to_string();
                move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime")
                        .block_on(async { set_activation(&state, &id, true).await })
                }
            });
            // Open-open rendezvous: the non-blocking open retries until the
            // activation actually parks inside the ledger read (with its
            // binding commit written and its backup on disk) — and a bounded
            // deadline turns a regression that kills the activation early
            // into a fast, loud failure instead of a suite-wide hang.
            use std::os::unix::fs::OpenOptionsExt as _;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut fifo = loop {
                match std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&ledger)
                {
                    Ok(file) => break file,
                    Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                        if std::time::Instant::now() >= deadline {
                            panic!("the activation never reached the ledger read within 5s");
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(error) => panic!("open the ledger fifo: {error}"),
                }
            };
            std::fs::create_dir_all(ledger.with_extension("mcpstore-tmp"))
                .expect("poison the ledger temp");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
                .expect("freeze the fixture dir");
            fifo.write_all(br#"{"entries":[]}"#).expect("feed the ledger payload");
            drop(fifo);
            let error = handle
                .join()
                .expect("activation joins")
                .expect_err("the poisoned save fails the activation");
            assert!(
                error.to_string().contains("Failed to save"),
                "the ledger save fails at its temp path: {error}"
            );
            // The frozen dir fails the compensation at its FIRST step —
            // claiming the consumed-version name — so the backup is
            // preserved untouched and the error ENDS with its exact path.
            // Parse that path out and prove the file is there with the
            // pre-commit bytes (readable through the frozen dir's r-x): the
            // recovery tail is a real file, not prose.
            let text = error.to_string();
            assert!(
                text.contains("claiming a consumed-version name to move the binding registry aside failed"),
                "the frozen parent fails the compensation's first step: {error}"
            );
            let marker = "the pre-commit registry is preserved at ";
            let at = text
                .rfind(marker)
                .expect("the error names the preserved backup");
            let preserved = std::path::PathBuf::from(pinned_recovery_path(
                &text[at + marker.len()..],
            ));
            assert!(
                text.ends_with(&format!(
                    "{}` to install it as the binding registry)",
                    preserved.display()
                )),
                "the preserved path rides the error's tail hint: {error}"
            );
            let expected_bytes: &[u8] = if id == "detected-only" {
                &first[..]
            } else {
                &after_act1.borrow()[..]
            };
            assert_eq!(
                std::fs::read(&preserved)
                    .unwrap_or_else(|error| panic!("the preserved backup is readable: {error}"))
                    .as_slice(),
                expected_bytes,
                "the preserved backup holds this activation's pre-commit bytes: {}",
                preserved.display()
            );
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
                .expect("unfreeze the fixture dir");
            error
        };
        let scan_backups = || -> Vec<std::path::PathBuf> {
            let mut found: Vec<std::path::PathBuf> = std::fs::read_dir(ledger.parent().expect("config dir"))
                .expect("list config dir")
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .is_some_and(|ext| ext.to_string_lossy().ends_with("mcpstore-backup"))
                })
                .collect();
            found.sort();
            found
        };

        // Activation 1 — same-name save failure with a failed swap-back: its
        // backup survives as the only copy of the seeded registry, and the
        // registry keeps the committed version.
        failing_activation(&state, "detected-only");
        let after_first = std::fs::read(&bindings).expect("the committed registry survives");
        *after_act1.borrow_mut() = after_first.clone();
        assert_ne!(
            after_first.as_slice(),
            &first[..],
            "the first commit's registry content is distinguishable from the seeded one"
        );

        // Activation 2 — another client's save failure, starting from the
        // FIRST commit's registry: this backup holds the first commit's
        // bytes, distinguishable from the preserved first backup, so an
        // overwrite of the preserved backup with "this round's" snapshot is
        // detectable.
        let mode_before_act2 = std::fs::metadata(&bindings)
            .expect("registry metadata")
            .permissions()
            .mode()
            & 0o777;
        failing_activation(&state, "alpha");
        let backups = scan_backups();
        assert_eq!(
            backups.len(),
            2,
            "each failed commit preserved its own backup: {backups:?}"
        );
        // Identify the backups by CONTENT, not by name: the first holds the
        // seeded bytes, the second the first commit's registry.
        let backup1 = backups
            .iter()
            .find(|path| std::fs::read(path).expect("backup readable").as_slice() == &first[..])
            .expect("one preserved backup holds the original seeded bytes");
        let backup2 = backups
            .iter()
            .find(|path| {
                std::fs::read(path).expect("backup readable").as_slice() == after_first.as_slice()
            })
            .expect("one preserved backup holds the first commit's bytes");
        assert_ne!(
            backup1, backup2,
            "the two preserved backups must be distinct files"
        );
        assert_eq!(
            std::fs::metadata(backup1)
                .expect("backup metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "the first preserved backup keeps the seeded permission bits: {}",
            backup1.display()
        );
        assert_eq!(
            std::fs::metadata(backup2)
                .expect("backup metadata")
                .permissions()
                .mode()
                & 0o777,
            mode_before_act2,
            "the second preserved backup keeps the registry's mode at its activation: {}",
            backup2.display()
        );

        // Remaining shapes with every obstruction cleared: a same-name and an
        // other-client SUCCESS each consume only their own backup. The FIFO
        // parked at the ledger path by the failing activations goes too — a
        // success must read a real (absent) ledger, not block on a pipe.
        std::fs::remove_file(&ledger).ok();
        std::fs::remove_dir_all(ledger.with_extension("mcpstore-tmp"))
            .expect("unpoison the ledger temp");
        // Same-name success: re-break the binding, the activation succeeds
        // and consumes only its own backup.
        std::fs::write(&bindings, first).expect("re-break the same-name binding");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async { set_activation(&state, "detected-only", true).await })
            .expect("the same-name activation succeeds");
        // Other-client success: break alpha's binding, same expectation.
        std::fs::write(
            &bindings,
            br#"{"bindings":{"detected-only":{"agent_id":"detected-only","created_at_unix_ms":42},"alpha":{"agent_id":"other-scope","created_at_unix_ms":8},"unrelated":{"agent_id":"unrelated","created_at_unix_ms":7}}}"#,
        )
        .expect("re-break the alpha binding");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async { set_activation(&state, "alpha", true).await })
            .expect("the other-client activation succeeds");

        let backups = scan_backups();
        assert_eq!(
            backups.len(),
            2,
            "the succeeding activations consumed only their own backups: {backups:?}"
        );
        let bytes_of = |path: &std::path::Path| std::fs::read(path).expect("backup readable");
        let backup1 = backups
            .iter()
            .find(|path| bytes_of(path).as_slice() == &first[..])
            .expect("the original backup still exists with its bytes");
        let backup2 = backups
            .iter()
            .find(|path| bytes_of(path).as_slice() == &after_first[..])
            .expect("the second backup still exists with its bytes");
        // And both preserved backups are still usable: swapping them back
        // brings each round's registry back.
        std::fs::rename(backup1, &bindings).expect("manual swap-back from the first backup");
        assert_eq!(
            std::fs::read(&bindings).expect("registry readable").as_slice(),
            &first[..],
            "the preserved backup still swaps the old registry back"
        );
        std::fs::rename(backup2, &bindings).expect("manual swap-back from the second backup");
        assert_eq!(
            std::fs::read(&bindings).expect("registry readable").as_slice(),
            &after_first[..],
            "the second round's backup still swaps its registry back"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// P1-C: a delayed observer carrying an older generation of a recycled
    /// PID can neither rewrite the boot, take the child, nor spend the slot's
    /// restore. The matching generation still works — and a terminal observed
    /// after readiness stays a committed launch whose backend is kept.
    #[tokio::test]
    async fn same_pid_older_generation_cannot_rewrite_or_take_a_launch() {
        let (store, _dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        // Two DISTINCT runtimes: the candidate displaces a live one, so the
        // restore handback is observable as a pointer change. One Arc reused
        // through register+restore would make a removed restore call
        // invisible — the slot would hold "the same" runtime either way.
        let displaced = runtime_with_hot_mount(&store, false).await;
        let candidate = runtime_with_hot_mount(&store, false).await;
        let generation;
        {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            slot.register(Arc::clone(&displaced), Vec::new());
            // One register per Arc: re-registering the candidate would make
            // it its own displaced runtime and hide the handback.
            generation = slot.register(Arc::clone(&candidate), Vec::new());
        }
        let stale = generation - 1;
        *state.gateway.lock().expect("gateway lock") =
            Some(launch_process(777, generation));
        *state.gateway_boot.lock().expect("boot lock") =
            Some(GatewayBoot::new(GatewayBootPhase::Spawning));

        // Contrast 1 (kept): the stale same-PID observer is rejected.
        assert!(
            !update_gateway_boot(
                &state,
                777,
                stale,
                GatewayBoot::new(GatewayBootPhase::Binding)
            ),
            "a stale generation does not rewrite the boot"
        );
        assert_eq!(
            state
                .gateway_boot
                .lock()
                .expect("boot lock")
                .as_ref()
                .map(|boot| boot.phase),
            Some(GatewayBootPhase::Spawning)
        );
        assert!(
            fail_gateway(&state, 777, stale, "stale observer".into()).is_none(),
            "a stale generation does not take the child"
        );
        {
            let slot = state.gateway_backend.lock().expect("slot lock");
            assert!(
                Arc::ptr_eq(&ready_runtime(&slot), &candidate),
                "the stale rejection leaves the candidate in the slot"
            );
            // The stale rejection must not have spent the restore: the
            // matching-generation control below still finds it available.
        }

        // Positive control: the matching generation is accepted — and the
        // failed launch hands the slot back to the DISPLACED runtime.
        assert!(update_gateway_boot(
            &state,
            777,
            generation,
            GatewayBoot::new(GatewayBootPhase::Binding)
        ));
        let taken = fail_gateway(&state, 777, generation, "matched observer".into());
        assert!(taken.is_some(), "the matching generation takes its child");
        assert_eq!(
            state
                .gateway_boot
                .lock()
                .expect("boot lock")
                .as_ref()
                .map(|boot| boot.phase),
            Some(GatewayBootPhase::Failed)
        );
        {
            let slot = state.gateway_backend.lock().expect("slot lock");
            assert!(
                Arc::ptr_eq(&ready_runtime(&slot), &displaced),
                "the failed launch hands the slot to the DISPLACED runtime — a removed restore would leave the failed candidate serving"
            );
        }
        assert!(
            fail_gateway(&state, 777, generation, "second observer".into()).is_none(),
            "the restore was spent exactly once: a replayed verdict is a no-op"
        );
        // The spent verdict is a no-op at the SLOT level too — the path the
        // consumer retry would reach. A same-generation restore replay must
        // return nothing AND leave the restored (displaced) runtime serving:
        // taking the displaced slot a second time would return None but
        // CLEAR the slot, silently dropping the restored backend.
        {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            assert!(
                slot.restore(generation).is_none(),
                "a same-generation replay spends no second restore"
            );
        }
        {
            let slot = state.gateway_backend.lock().expect("slot lock");
            assert!(
                Arc::ptr_eq(&ready_runtime(&slot), &displaced),
                "the replayed restore must leave the displaced runtime serving, not an emptied slot"
            );
        }
    }

    /// P1-C, contrast 2 (kept): a terminal observed after readiness belongs to
    /// a committed launch — the failure records, but the slot's committed
    /// backend and its retired displaced state stay untouched.
    #[tokio::test]
    async fn a_terminal_after_readiness_keeps_the_committed_backend() {
        let (store, _dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        let runtime = runtime_with_hot_mount(&store, false).await;
        let generation = reuse_launch_slot(&state, &runtime);
        {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            slot.commit(generation);
        }
        *state.gateway.lock().expect("gateway lock") =
            Some(launch_process(888, generation));
        *state.gateway_boot.lock().expect("boot lock") = Some(GatewayBoot::new(GatewayBootPhase::Ready));

        let taken = fail_gateway(&state, 888, generation, "died once ready".into());
        assert!(taken.is_some());
        {
            let slot = state.gateway_backend.lock().expect("slot lock");
            // A committed launch spends no restore: had one fired, the slot
            // would hand back the (retired) displaced runtime — None — and
            // the observation below would be Absent, not this runtime.
            assert!(Arc::ptr_eq(
                &ready_runtime(&slot),
                &runtime
            ));
        }
        assert_eq!(
            state
                .gateway_boot
                .lock()
                .expect("boot lock")
                .as_ref()
                .map(|boot| boot.phase),
            Some(GatewayBootPhase::Failed)
        );
    }

    /// P1-B: a lifecycle change cancelled while it waits for the reconcile's
    /// update lock persists nothing — the commit itself is synchronous under
    /// the lock, so the cancellation can only land before it.
    #[tokio::test(flavor = "multi_thread")]
    async fn deactivation_cancelled_at_the_commit_wait_persists_nothing() {
        let (store, dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        let runtime = runtime_with_hot_mount(&store, false).await;
        {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            slot.register(Arc::clone(&runtime), Vec::new());
        }
        let ledger = dir.join("gateway-wired.json");
        mcpstore::client_wire::wire_gateway("alpha", &ledger).expect("seed the wired ledger");

        let (release_tx, _barrier) = hold_update_lock(&runtime);
        tokio::time::sleep(Duration::from_millis(100)).await;

        let st = Arc::clone(&state);
        let request = tokio::spawn(async move { set_activation(&st, "alpha", false).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !request.is_finished(),
            "deactivation parks on the commit lock with nothing written"
        );
        request.abort();
        let _ = request.await;
        release_tx.send(()).expect("barrier release");

        let wired = mcpstore::client_wire::load_wired_state(&ledger).expect("ledger readable");
        assert!(
            wired.entries.iter().any(|entry| entry.client_id == "alpha"),
            "a cancelled deactivation persists nothing"
        );
    }

    /// P1-B: the same guarantee for uninstall — a request dropped during the
    /// commit lock wait leaves the ledger exactly as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn uninstall_cancelled_at_the_commit_wait_persists_nothing() {
        let (store, dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        let runtime = runtime_with_hot_mount(&store, false).await;
        {
            let mut slot = state.gateway_backend.lock().expect("slot lock");
            slot.register(Arc::clone(&runtime), Vec::new());
        }
        let ledger = dir.join("gateway-wired.json");
        mcpstore::client_wire::wire_gateway("alpha", &ledger).expect("seed the wired ledger");

        let (release_tx, _barrier) = hold_update_lock(&runtime);
        tokio::time::sleep(Duration::from_millis(100)).await;

        let st = Arc::clone(&state);
        let request = tokio::spawn(async move { uninstall_client(&st, "alpha").await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !request.is_finished(),
            "uninstall parks on the commit lock with nothing written"
        );
        request.abort();
        let _ = request.await;
        release_tx.send(()).expect("barrier release");

        let wired = mcpstore::client_wire::load_wired_state(&ledger).expect("ledger readable");
        assert!(
            wired.entries.iter().any(|entry| entry.client_id == "alpha"),
            "a cancelled uninstall persists nothing"
        );
    }

    /// A throwaway HOME/USERPROFILE for tests that must touch the real
    /// plugin-directory layout; the mutex serializes env access across the
    /// parallel harness (same discipline as the SDK document tests).
    fn cli_home_guard(tag: &str) -> CliHomeGuard {
        static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
        let root = std::env::temp_dir()
            .join(format!("mcpstore-cli-home-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp home");
        let previous_home = std::env::var_os("HOME");
        let previous_profile = std::env::var_os("USERPROFILE");
        std::env::set_var("HOME", &root);
        std::env::set_var("USERPROFILE", &root);
        CliHomeGuard {
            _serial: serial,
            root,
            previous_home,
            previous_profile,
        }
    }

    struct CliHomeGuard {
        _serial: std::sync::MutexGuard<'static, ()>,
        root: std::path::PathBuf,
        previous_home: Option<std::ffi::OsString>,
        previous_profile: Option<std::ffi::OsString>,
    }

    impl Drop for CliHomeGuard {
        fn drop(&mut self) {
            match &self.previous_home {
                Some(home) => std::env::set_var("HOME", home),
                None => std::env::remove_var("HOME"),
            }
            match &self.previous_profile {
                Some(profile) => std::env::set_var("USERPROFILE", profile),
                None => std::env::remove_var("USERPROFILE"),
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// P1-6: the ledger revoke must not jump an in-flight binding commit.
    /// The commit holds the registry lock until its own ledger write lands;
    /// a revoke that skips that lock lands between the commit's removal and
    /// its write and leaves the entry behind. The holder RE-ADDS the entry
    /// while holding the lock: the uninstall must wait out the hold and
    /// remove what the holder wrote — never the pre-hold state.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_ledger_revoke_waits_for_the_registry_lock_to_vacate() {
        // The uninstall's market stage reads the real plugin layout, so the
        // HOME swap must cover this body too: the guard's mutex serializes
        // against the other HOME-swapped test, and this test's own empty
        // home pins the expected "not installed" market failure.
        let _home = cli_home_guard("ledger-revoke-lock");
        let (store, dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        let ledger = dir.join("gateway-wired.json");
        mcpstore::client_wire::wire_gateway("alpha", &ledger).expect("seed the wired ledger");
        let bindings = ledger.with_file_name("client-agents.json");

        let holding = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let proceed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let holder = {
            let holding = Arc::clone(&holding);
            let proceed = Arc::clone(&proceed);
            let bindings = bindings.clone();
            let ledger = ledger.clone();
            std::thread::spawn(move || {
                let lock = mcpstore::client_agent::lock_client_agent_registry(&bindings)
                    .expect("holder takes the registry lock");
                holding.store(true, std::sync::atomic::Ordering::SeqCst);
                while !proceed.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                // The commit's ledger write happens under the same hold.
                mcpstore::client_wire::wire_gateway("alpha", &ledger)
                    .expect("holder wires alpha");
                drop(lock);
            })
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !holding.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the lock holder never took the lock"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let st = Arc::clone(&state);
        let request = tokio::spawn(async move { uninstall_client(&st, "alpha").await });
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !request.is_finished(),
            "the uninstall parks while the commit holds the registry lock"
        );
        proceed.store(true, std::sync::atomic::Ordering::SeqCst);
        holder.join().expect("the holder joins");
        let outcome = request
            .await
            .expect("the uninstall joins");
        // The market stage fails (no plugin planted here — the home guard
        // gives this test its own empty home) — the error proves the revoke
        // already happened; this test observes the ledger sequencing.
        assert!(
            outcome
                .as_ref()
                .err()
                .is_some_and(|error| error.to_string().contains("not installed")),
            "the uninstall completes its revoke and fails at the market stage: {outcome:?}"
        );
        let wired = mcpstore::client_wire::load_wired_state(&ledger).expect("ledger readable");
        assert!(
            !wired.entries.iter().any(|entry| entry.client_id == "alpha"),
            "the revoke that waited out the hold removes the holder's entry"
        );
    }

    /// P1-6, compensation row: a binding commit parked inside its
    /// compensation still holds the registry lock. The uninstall must wait
    /// out the park and then decide on the FINALIZED registry: the restore
    /// puts the legacy binding back, and the uninstall's delete removes
    /// exactly that binding while the unrelated one survives.
    #[tokio::test(flavor = "multi_thread")]
    async fn uninstall_waits_out_a_parked_compensation_and_cleans_the_restored_scope() {
        let _home = cli_home_guard("uninstall-parked-compensation");
        // The market stage needs the manifest at the real plugin layout.
        let alpha_dir = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .expect("temp home")
            .join(".mcpstore")
            .join("plugins")
            .join("alpha");
        std::fs::create_dir_all(&alpha_dir).expect("plant the plugin dir");
        std::fs::write(alpha_dir.join("plugin.toml"), "[plugin]\nid = \"alpha\"\n")
            .expect("plant the manifest");

        let (store, dir) = isolated_store();
        let state = state_for_store(Arc::clone(&store));
        let ledger = dir.join("gateway-wired.json");
        let bindings = ledger.with_file_name("client-agents.json");
        std::fs::write(
            &bindings,
            br#"{"bindings":{"alpha":{"agent_id":"legacy-scope","created_at_unix_ms":1},"beta":{"agent_id":"beta","created_at_unix_ms":2}}}"#,
        )
        .expect("seed the binding registry");
        // No pre-seeded ledger entry for alpha: wire_gateway short-circuits
        // on an existing entry without touching the disk, and this test
        // needs the bind's ledger write to actually land at the poisoned
        // temp path and fail there.

        // The bind's ledger write fails at the poisoned temp path, so the
        // commit compensates — and the seam parks that compensation while it
        // still holds the registry lock. The seam is process-global: take
        // the window lock for the whole body.
        let seam = super::SEAM_WINDOW
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let tmp = ledger.with_extension("mcpstore-tmp");
        std::fs::create_dir_all(&tmp).expect("poison the ledger temp");
        *super::HOLD_COMPENSATION
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(bindings.clone());
        let worker = {
            let bindings = bindings.clone();
            let ledger = ledger.clone();
            std::thread::spawn(move || super::bind_client_entry(&bindings, &ledger, "alpha"))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !super::COMPENSATION_PARKED.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the commit never reached its compensation"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let st = Arc::clone(&state);
        let request = tokio::spawn(async move { uninstall_client(&st, "alpha").await });
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            !request.is_finished(),
            "the uninstall parks while the compensation holds the registry lock"
        );

        std::fs::remove_dir_all(&tmp).expect("unpoison the ledger temp");
        *super::HOLD_COMPENSATION
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        let outcome = request.await.expect("the uninstall joins");
        assert!(
            outcome.is_ok(),
            "the waited-out uninstall completes: {outcome:?}"
        );
        let bind_error = worker.join().expect("the commit worker joins");
        assert!(bind_error.is_err(), "the commit still failed at its ledger write");

        let registry: mcpstore::client_agent::ClientAgentRegistry =
            serde_json::from_slice(&std::fs::read(&bindings).expect("registry readable"))
                .expect("registry parses");
        assert!(
            !registry.bindings.contains_key("alpha"),
            "the uninstall removes the restored legacy binding"
        );
        assert!(
            registry.bindings.contains_key("beta"),
            "the unrelated binding survives"
        );
        let wired = mcpstore::client_wire::load_wired_state(&ledger).expect("ledger readable");
        assert!(
            !wired.entries.iter().any(|entry| entry.client_id == "alpha"),
            "the waited-out revoke removes the wired entry"
        );
        drop(seam);
    }
}
