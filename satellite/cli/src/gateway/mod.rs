//! Gateway: projects the store's services as one configurable MCP surface over
//! streamable-http (the only transport). What gets exposed and where it routes are setup
//! options, not MCP-serving boilerplate.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use mcpstore::{
    config::{
        GatewayCallsConfig, McpStoreExtension, ScopeDeclarations, ScopeDescriptor, ServerConfig,
    },
    events::{bus::EventHandler, Event},
    ContentItem, InstanceId, MCPStore, McpExecutionOptions, McpToolExecution, OpenApiBundleOptions,
    OpenApiImportOptions, OpenApiRefCachePolicy, PromptRoutePatch, ResourceRoutePatch,
    ResourceTemplateRoutePatch, ScopeRef, ToolRoutePatch,
};
use rmcp::{
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        GetPromptRequestParams, GetPromptResponse, GetPromptResult, Implementation,
        ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
        PaginatedRequestParams, Prompt, ProtocolVersion, ReadResourceRequestParams,
        ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ResourceTemplate,
        ServerCapabilities, ServerConfig as McpServerConfig, SubscriptionFilter, Tool,
        ToolAnnotations,
    },
    service::SubscriptionContext,
    transport::{
        streamable_http_server::session::local::LocalSessionManager, StreamableHttpServerConfig,
        StreamableHttpService,
    },
    ErrorData, ServerHandler,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

/// Alias for the dynamic error type used by the gateway runner.
pub type BoxErr = Box<dyn std::error::Error>;

/// Gateway exposure setup: which scope/instance is projected, where it binds (HTTP only),
/// and which management tool families are visible.
///
/// `scope` is the generic mount's surface; `agent_scopes` are additional
/// dedicated mounts at `/mcp/<agent_id>` (caller-less, so their FS catalog
/// binding carries no client id). Both are part of launch identity: a runtime
/// whose sets differ from a request is rebuilt in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayOptions {
    pub scope: ScopeRef,
    pub agent_scopes: Vec<String>,
    pub instance_id: Option<InstanceId>,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub session_key: Option<String>,
    pub expose_session_state_tools: bool,
    pub expose_tool_route_tools: bool,
    pub expose_prompt_route_tools: bool,
    pub expose_resource_route_tools: bool,
    pub expose_openapi_tools: bool,
    pub expose_service_tools: bool,
    pub expose_kv_tools: bool,
    pub expose_search_tools: bool,
}

impl GatewayOptions {
    /// Does a mount of this launch already serve `scope`'s public surface?
    pub fn covers(&self, scope: &ScopeRef) -> bool {
        match scope {
            ScopeRef::Store => matches!(self.scope, ScopeRef::Store),
            ScopeRef::Agent { agent_id } => {
                matches!(&self.scope, ScopeRef::Agent { agent_id: id } if id == agent_id)
                    || self.agent_scopes.iter().any(|id| id == agent_id)
            }
        }
    }

    /// A copy of this launch with `scope`'s surface added (deduplicated).
    pub fn with_scope(&self, scope: &ScopeRef) -> Self {
        let mut next = self.clone();
        match scope {
            ScopeRef::Store => next.scope = ScopeRef::Store,
            ScopeRef::Agent { agent_id } => {
                if !next.covers(scope) {
                    next.agent_scopes.push(agent_id.clone());
                }
            }
        }
        next
    }
}

impl Default for GatewayOptions {
    fn default() -> Self {
        Self {
            scope: ScopeRef::Store,
            agent_scopes: Vec::new(),
            instance_id: None,
            host: "127.0.0.1".to_string(),
            port: 1828,
            path: "/mcp".to_string(),
            session_key: None,
            expose_session_state_tools: false,
            expose_tool_route_tools: false,
            expose_prompt_route_tools: false,
            expose_resource_route_tools: false,
            expose_openapi_tools: false,
            expose_service_tools: false,
            expose_kv_tools: false,
            expose_search_tools: false,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct GatewayLaunchDescriptor {
    pub url: String,
}

pub const GATEWAY_BOOT_PREFIX: &str = "[GATEWAY_BOOT]";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayBootPhase {
    Spawning,
    Mounting,
    Binding,
    Ready,
    Failed,
}

impl GatewayBootPhase {
    pub fn is_starting(self) -> bool {
        !matches!(self, Self::Ready | Self::Failed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GatewayBoot {
    pub phase: GatewayBootPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl GatewayBoot {
    pub fn new(phase: GatewayBootPhase) -> Self {
        Self {
            phase,
            done: None,
            total: None,
            message: None,
            error: None,
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            phase: GatewayBootPhase::Failed,
            done: None,
            total: None,
            message: None,
            error: Some(error.into()),
        }
    }
}

pub type GatewayBootReporter = Arc<dyn Fn(GatewayBoot) + Send + Sync>;

/// Machine-readable child boot progress on stderr; the daemon consumes these
/// lines. Runtime mount reconciliation must not reopen the completed boot.
pub(crate) fn report_gateway_boot(boot: GatewayBoot) {
    static BOOT_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    if !BOOT_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let encoded = serde_json::to_string(&boot).expect("gateway boot progress serializes");
    eprintln!("{GATEWAY_BOOT_PREFIX} {encoded}");
    if matches!(
        boot.phase,
        GatewayBootPhase::Ready | GatewayBootPhase::Failed
    ) {
        BOOT_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What kind of business call a routed record represents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayCallKind {
    Tool,
    Prompt,
    Resource,
}

/// Actual lifecycle state; a recent completion is never "calling".
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayCallPhase {
    Routing,
    /// Resolved to an instance but not yet admitted by the pool's per-instance
    /// call window: the call is parked in the bounded wait queue, still
    /// attributed to the instance it resolved to.
    Queued,
    CallingUpstream,
    Succeeded,
    Failed,
}

/// One routed business call through the gateway (management tools excluded).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GatewayCallRecord {
    pub seq: u64,
    pub call_id: String,
    pub phase: GatewayCallPhase,
    pub upstream_name: Option<String>,
    pub namespace_applied: bool,
    pub name_mapped: bool,
    pub error: Option<String>,
    /// FailureCode vocabulary of the failure (`call_timed_out`,
    /// `call_cancelled`, connection family, …). None = no store-level code:
    /// protocol errors and restart repairs explain themselves in `error`.
    #[serde(default)]
    pub error_code: Option<String>,
    pub routing_ms: Option<u64>,
    pub request_write_ms: Option<u64>,
    pub first_byte_ms: Option<u64>,
    pub response_read_ms: Option<u64>,
    pub at_unix_ms: u64,
    /// Mount the call came through (`/mcp/<id>`); None = the generic `/mcp`.
    pub caller: Option<String>,
    pub kind: GatewayCallKind,
    /// Tool/prompt name, or the resolved upstream URI for resources.
    pub name: String,
    pub instance_id: Option<InstanceId>,
    pub service_name: String,
    pub duration_ms: u64,
    pub success: bool,
}

/// Bounded in-memory ring of recent routed calls; read by the app-plane /gateway/requests
/// with `?after=<seq>` long-polling (watch wakes the waiter on each push).
pub struct GatewayCallLog {
    records: std::sync::Mutex<std::collections::VecDeque<GatewayCallRecord>>,
    latest: std::sync::atomic::AtomicU64,

    history: Option<Arc<history::GatewayCallHistory>>,
    config: GatewayCallsConfig,
    changed: tokio::sync::watch::Sender<u64>,
}

pub(crate) fn new_gateway_call_id() -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    )
}

impl GatewayCallLog {
    pub fn new() -> Arc<Self> {
        Self::from_saved(Vec::new(), None, GatewayCallsConfig::default())
    }

    pub fn open(
        path: &std::path::Path,
        config: &GatewayCallsConfig,
    ) -> rusqlite::Result<Arc<Self>> {
        let (history, mut saved) = history::GatewayCallHistory::open(path, config)?;
        saved.sort_by_key(|record| record.seq);
        let mut latest = saved.last().map_or(0, |record| record.seq);
        let mut repaired = Vec::new();
        for record in &mut saved {
            if !matches!(
                record.phase,
                GatewayCallPhase::Routing | GatewayCallPhase::Queued | GatewayCallPhase::CallingUpstream
            ) {
                continue;
            }
            latest += 1;
            record.seq = latest;
            record.phase = GatewayCallPhase::Failed;
            record.success = false;
            record.error = Some("Gateway restarted before this call completed".to_string());
            record.duration_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .saturating_sub(record.at_unix_ms as u128) as u64;
            if config.enabled && config.persist {
                repaired.push(record.clone());
            }
        }
        let log = Self::from_saved(saved, Some(history), config.clone());
        for record in repaired {
            if let Some(history) = &log.history {
                history.save(record);
            }
        }
        Ok(log)
    }

    fn from_saved(
        mut saved: Vec<GatewayCallRecord>,
        history: Option<Arc<history::GatewayCallHistory>>,
        config: GatewayCallsConfig,
    ) -> Arc<Self> {
        saved.sort_by_key(|record| record.seq);
        let latest = saved.last().map_or(0, |record| record.seq);
        let records = saved
            .into_iter()
            .rev()
            .take(config.memory_capacity)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let (changed, _) = tokio::sync::watch::channel(latest);
        Arc::new(Self {
            records: std::sync::Mutex::new(records),
            latest: std::sync::atomic::AtomicU64::new(latest),
            history,
            config,
            changed,
        })
    }

    /// Compatibility helper for callers that only have a completed result.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        caller: Option<&str>,
        kind: GatewayCallKind,
        name: &str,
        instance_id: InstanceId,
        service_name: &str,
        duration: std::time::Duration,
        success: bool,
    ) {
        let mut record = self.new_record(caller, kind, name, Some(instance_id), service_name);
        record.phase = if success {
            GatewayCallPhase::Succeeded
        } else {
            GatewayCallPhase::Failed
        };
        record.duration_ms = duration.as_millis() as u64;
        record.success = success;
        self.update(record);
    }

    fn new_record(
        &self,
        caller: Option<&str>,
        kind: GatewayCallKind,
        name: &str,
        instance_id: Option<InstanceId>,
        service_name: &str,
    ) -> GatewayCallRecord {
        GatewayCallRecord {
            seq: 0,
            call_id: new_gateway_call_id(),
            phase: GatewayCallPhase::Routing,
            upstream_name: None,
            namespace_applied: false,
            name_mapped: false,
            error: None,
            error_code: None,
            routing_ms: None,
            request_write_ms: None,
            first_byte_ms: None,
            response_read_ms: None,
            at_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            caller: caller.map(str::to_string),
            kind,
            name: name.to_string(),
            instance_id,
            service_name: service_name.to_string(),
            duration_ms: 0,
            success: false,
        }
    }

    fn begin(
        self: &Arc<Self>,
        caller: Option<&str>,
        kind: GatewayCallKind,
        name: &str,
        instance_id: Option<InstanceId>,
        service_name: &str,
        frame_call_id: Option<&str>,
    ) -> PendingGatewayCall {
        let mut record = self.new_record(caller, kind, name, instance_id, service_name);
        if let Some(call_id) = frame_call_id {
            record.call_id = call_id.to_string();
        }
        let trace = mcpstore::telemetry::CallTrace::register(record.call_id.clone());
        let pending = PendingGatewayCall {
            log: Arc::clone(self),
            record,
            trace,
            started: std::time::Instant::now(),
            finished: false,
        };
        pending.publish();
        pending
    }

    fn update(&self, mut record: GatewayCallRecord) {
        if !self.config.enabled {
            return;
        }
        let seq;
        {
            let mut records = self.records.lock().unwrap();
            seq = self.latest.load(std::sync::atomic::Ordering::Relaxed) + 1;
            record.seq = seq;
            if let Some(index) = records
                .iter()
                .position(|current| current.call_id == record.call_id)
            {
                records.remove(index);
            }
            while records.len() >= self.config.memory_capacity {
                records.pop_front();
            }
            records.push_back(record.clone());
            self.latest.store(seq, std::sync::atomic::Ordering::Relaxed);
        }
        if self.config.persist {
            if let Some(history) = &self.history {
                history.save(record);
            }
        }
        let _ = self.changed.send(seq);
    }

    pub fn latest_seq(&self) -> u64 {
        self.latest.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Test-only: durably write one terminal record through the history writer
    /// so cross-module tests can seed the telemetry DB the way a real child
    /// gateway would have.
    #[cfg(test)]
    pub(crate) fn seed_persisted_record(
        path: &std::path::Path,
        config: &GatewayCallsConfig,
        caller: Option<&str>,
        kind: GatewayCallKind,
        name: &str,
        service_name: &str,
        seq: u64,
    ) -> GatewayCallRecord {
        let mut record = Self::new().new_record(caller, kind, name, None, service_name);
        record.seq = seq;
        record.phase = GatewayCallPhase::Succeeded;
        record.success = true;
        let (history, _) = history::GatewayCallHistory::open(path, config).unwrap();
        history.save(record.clone());
        history.flush();
        record
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Latest state per call with `seq > after`, oldest first.
    pub fn snapshot_after(&self, after: u64) -> Vec<GatewayCallRecord> {
        self.snapshot_page(after).1
    }

    /// Atomically pair the long-poll cursor with the records it represents.
    pub fn snapshot_page(&self, after: u64) -> (u64, Vec<GatewayCallRecord>) {
        let records = self.records.lock().unwrap();
        let latest = self.latest.load(std::sync::atomic::Ordering::Relaxed);
        let page = records
            .iter()
            .filter(|record| record.seq > after)
            .cloned()
            .collect();
        (latest, page)
    }

    /// Durable call log from the telemetry DB, for reads while no gateway child
    /// owns the in-memory log. Returns `(latest_seq, records_after_after)`.
    ///
    /// Calls left mid-flight by a shutdown are reported as failed. The DB keeps
    /// the untouched snapshot; only this view is adjusted, so the next boot's
    /// [`Self::open`] remains the single authority on repairing and re-seq'ing
    /// interrupted records.
    pub fn load_persisted(
        path: &std::path::Path,
        config: &GatewayCallsConfig,
        after: u64,
    ) -> rusqlite::Result<(u64, Vec<GatewayCallRecord>)> {
        let (latest, mut saved) = history::load_saved(path, config)?;
        for record in &mut saved {
            if !matches!(
                record.phase,
                GatewayCallPhase::Routing | GatewayCallPhase::Queued | GatewayCallPhase::CallingUpstream
            ) {
                continue;
            }
            record.phase = GatewayCallPhase::Failed;
            record.success = false;
            record.error = Some(STOPPED_BEFORE_COMPLETION.to_string());
            record.duration_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .saturating_sub(record.at_unix_ms as u128) as u64;
        }
        let page = saved
            .into_iter()
            .filter(|record| record.seq > after)
            .collect();
        Ok((latest, page))
    }
}

/// Shown for a call the gateway stopped on before it could finish. Distinct
/// from [`Self::open`]'s restart wording, which describes the same record from
/// the next boot's point of view.
const STOPPED_BEFORE_COMPLETION: &str = "Gateway stopped before this call completed";

/// Publishes a failed terminal snapshot if the handler future is cancelled or
/// returns early. Successful completion disarms the guard exactly once.
struct PendingGatewayCall {
    log: Arc<GatewayCallLog>,
    record: GatewayCallRecord,
    trace: Arc<mcpstore::telemetry::CallTrace>,
    started: std::time::Instant,
    finished: bool,
}

impl PendingGatewayCall {
    fn publish(&self) {
        self.log.update(self.record.clone());
    }

    fn set_phase(&mut self, phase: GatewayCallPhase) {
        self.record.phase = phase;
        self.publish();
    }

    fn finish(mut self, success: bool, error: Option<String>, code: Option<String>) {
        self.complete(success, error, code);
    }

    fn complete(&mut self, success: bool, error: Option<String>, code: Option<String>) {
        if self.finished {
            return;
        }
        let timing = self.trace.timing();
        self.record.request_write_ms = timing.request_write_ms;
        self.record.first_byte_ms = timing.first_byte_ms;
        self.record.response_read_ms = timing.response_read_ms;
        self.record.duration_ms = self.started.elapsed().as_millis() as u64;
        self.record.phase = if success {
            GatewayCallPhase::Succeeded
        } else {
            GatewayCallPhase::Failed
        };
        self.record.success = success;
        self.record.error = error;
        self.record.error_code = code;
        self.finished = true;
        self.trace.unregister();
        self.log.update(self.record.clone());
    }
}

impl Drop for PendingGatewayCall {
    fn drop(&mut self) {
        if !self.finished {
            // The handler future was cancelled before any terminal answer —
            // from the gateway's side this is a cancelled call, and the
            // execution layer records the same verdict independently.
            self.complete(
                false,
                Some("Call ended before a terminal response was recorded".to_string()),
                Some(mcpstore::error::FailureCode::CallCancelled.as_str().to_string()),
            );
        }
    }
}

impl GatewayOptions {
    pub fn launch_descriptor(&self) -> GatewayLaunchDescriptor {
        GatewayLaunchDescriptor {
            url: format!("http://{}:{}{}", self.host, self.port, self.path),
        }
    }
}

const SESSION_STATE_LIST_TOOL: &str = "mcpstore_session_state_list";
const SESSION_STATE_GET_TOOL: &str = "mcpstore_session_state_get";
const SESSION_STATE_SET_TOOL: &str = "mcpstore_session_state_set";
const SESSION_STATE_DELETE_TOOL: &str = "mcpstore_session_state_delete";
const SESSION_STATE_CLEAR_TOOL: &str = "mcpstore_session_state_clear";
const SESSION_SNAPSHOT_EXPORT_TOOL: &str = "mcpstore_session_snapshot_export";
const SESSION_SNAPSHOT_IMPORT_TOOL: &str = "mcpstore_session_snapshot_import";
const TOOL_ROUTE_LIST_TOOL: &str = "mcpstore_tool_route_list";
const TOOL_ROUTE_GET_TOOL: &str = "mcpstore_tool_route_get";
const TOOL_ROUTE_SET_TOOL: &str = "mcpstore_tool_route_set";
const TOOL_ROUTE_DELETE_TOOL: &str = "mcpstore_tool_route_delete";
const PROMPT_ROUTE_LIST_TOOL: &str = "mcpstore_prompt_route_list";
const PROMPT_ROUTE_GET_TOOL: &str = "mcpstore_prompt_route_get";
const PROMPT_ROUTE_SET_TOOL: &str = "mcpstore_prompt_route_set";
const PROMPT_ROUTE_DELETE_TOOL: &str = "mcpstore_prompt_route_delete";
const RESOURCE_ROUTE_LIST_TOOL: &str = "mcpstore_resource_route_list";
const RESOURCE_ROUTE_GET_TOOL: &str = "mcpstore_resource_route_get";
const RESOURCE_ROUTE_SET_TOOL: &str = "mcpstore_resource_route_set";
const RESOURCE_ROUTE_DELETE_TOOL: &str = "mcpstore_resource_route_delete";
const RESOURCE_TEMPLATE_OVERRIDE_LIST_TOOL: &str = "mcpstore_resource_template_route_list";
const RESOURCE_TEMPLATE_OVERRIDE_GET_TOOL: &str = "mcpstore_resource_template_route_get";
const RESOURCE_TEMPLATE_OVERRIDE_SET_TOOL: &str = "mcpstore_resource_template_route_set";
const RESOURCE_TEMPLATE_OVERRIDE_DELETE_TOOL: &str = "mcpstore_resource_template_route_delete";
const OPENAPI_IMPORT_LIST_TOOL: &str = "mcpstore_openapi_import_list";
const OPENAPI_IMPORT_GET_TOOL: &str = "mcpstore_openapi_import_get";
const OPENAPI_IMPORT_SET_TOOL: &str = "mcpstore_openapi_import";
const OPENAPI_BUNDLE_TOOL: &str = "mcpstore_openapi_bundle";
const OPENAPI_BUNDLE_ARTIFACT_TOOL: &str = "mcpstore_openapi_bundle_artifact";
const SERVICE_LIST_TOOL: &str = "mcpstore_scope_instance_list";
const SERVICE_INFO_TOOL: &str = "mcpstore_service_scope_info";
const SERVICE_STATE_TOOL: &str = "mcpstore_service_state";
const SERVICE_CHECK_TOOL: &str = "mcpstore_instance_check";
const SERVICE_ADD_TOOL: &str = "mcpstore_service_definition_add";
const SERVICE_PATCH_TOOL: &str = "mcpstore_service_scope_set";
const SERVICE_REMOVE_TOOL: &str = "mcpstore_service_scope_remove";
const SERVICE_CONNECT_TOOL: &str = "mcpstore_instance_connect";
const SERVICE_DISCONNECT_TOOL: &str = "mcpstore_instance_disconnect";
const SERVICE_RESTART_TOOL: &str = "mcpstore_instance_restart";
const SERVICE_WAIT_TOOL: &str = "mcpstore_instance_wait";
const KV_HEALTH_TOOL: &str = "mcpstore_kv_health";
const KV_INSPECT_TOOL: &str = "mcpstore_kv_inspect";
const KV_SWITCH_TOOL: &str = "mcpstore_kv_switch";

use search::{
    active_helper_names, entries_from_tools, DiscoveryRows, Entry, EntryKind, SEARCH_PROMPT_HELPER,
    SEARCH_RESOURCE_HELPER, SEARCH_TOOLS_HELPER,
};

/// One upstream route behind an exposed gateway tool name.
#[derive(Clone)]
struct ToolRouteCandidate {
    instance_id: InstanceId,
    tool_name: String,
    /// Real service name for audit records; differs from the public one
    /// under a display-name override.
    service_name: String,
    /// Service name the mount shows for this route: an override's display
    /// name when one applies, the real name otherwise.
    display_service_name: String,
    namespace_applied: bool,
    name_mapped: bool,
    weight: i32,
}

/// Gateway-facing tool: one list entry, one or more weighted upstream routes.
/// Same exposed name keeps all candidates; call picks max weight, ties random.
#[derive(Clone)]
struct ToolBinding {
    tool: Tool,
    candidates: Vec<ToolRouteCandidate>,
}

impl ToolBinding {
    fn pick_route(&self) -> &ToolRouteCandidate {
        let max_weight = self
            .candidates
            .iter()
            .map(|candidate| candidate.weight)
            .max()
            .unwrap_or(0);
        let top: Vec<&ToolRouteCandidate> = self
            .candidates
            .iter()
            .filter(|candidate| candidate.weight == max_weight)
            .collect();
        debug_assert!(!top.is_empty());
        if top.len() == 1 {
            return top[0];
        }
        let index = rand::Rng::gen_range(&mut rand::thread_rng(), 0..top.len());
        top[index]
    }

    /// Public service names serving this tool, sorted without duplicates.
    fn display_services(&self) -> Vec<String> {
        self.candidates
            .iter()
            .map(|candidate| candidate.display_service_name.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(str::to_string)
            .collect()
    }
}

#[cfg(test)]
mod tool_binding_tests {
    use super::*;

    fn candidate(tool_name: &str, weight: i32) -> ToolRouteCandidate {
        ToolRouteCandidate {
            instance_id: "11111111-1111-1111-1111-111111111111".parse().unwrap(),
            tool_name: tool_name.into(),
            service_name: "svc".into(),
            display_service_name: "svc".into(),
            namespace_applied: false,
            name_mapped: true,
            weight,
        }
    }

    #[test]
    fn pick_route_keeps_only_highest_weight() {
        let binding = ToolBinding {
            tool: Tool::new_with_raw("search", None, Arc::new(Map::new())),
            candidates: vec![candidate("a", 1), candidate("b", 5), candidate("c", 5)],
        };
        for _ in 0..20 {
            let picked = binding.pick_route();
            assert_eq!(picked.weight, 5);
            assert!(picked.tool_name == "b" || picked.tool_name == "c");
        }
    }

    #[test]
    fn merged_tools_suppresses_the_colliding_helper_with_an_issue() {
        // A business tool owns "search_tools": that helper drops out of the
        // surface with a recorded issue; the business tool keeps its name.
        let search_helper = Tool::new_with_raw(
            SEARCH_TOOLS_HELPER,
            Some("find tools".into()),
            Arc::new(Map::new()),
        );
        let prompt_helper = Tool::new_with_raw(
            SEARCH_PROMPT_HELPER,
            Some("find prompts".into()),
            Arc::new(Map::new()),
        );
        let binding = ToolBinding {
            tool: Tool::new_with_raw(
                SEARCH_TOOLS_HELPER,
                Some("real upstream search".into()),
                Arc::new(Map::new()),
            ),
            candidates: vec![candidate("search_tools", 0)],
        };
        let mut bindings = HashMap::new();
        bindings.insert(SEARCH_TOOLS_HELPER.to_string(), binding);
        let management = GatewayManagementTools::default();
        let (tools, kept, issues) =
            merged_tools(&bindings, &management, &[search_helper, prompt_helper])
                .expect("no management families involved");
        assert_eq!(issues.len(), 1);
        assert!(matches!(
            &issues[0],
            ProjectionIssue::SearchHelperSuppressed { helper } if helper == SEARCH_TOOLS_HELPER
        ));
        assert_eq!(
            kept.iter()
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>(),
            [SEARCH_PROMPT_HELPER]
        );
        assert!(tools
            .iter()
            .any(|tool| tool.name.as_ref() == SEARCH_TOOLS_HELPER));
    }
}

/// Local MCP events remain hints to refresh; downstream listeners observe the
/// published mount snapshot, not an upstream event or an uncommitted write.
/// Holds the catalog weakly: once the mount is unmounted and all server
/// clones drop, the bus's retain_alive reaps the handler on its next publish.
#[derive(Debug)]
struct CatalogInvalidator {
    catalog: std::sync::Weak<GatewayCatalog>,
}

#[async_trait::async_trait]
impl EventHandler for CatalogInvalidator {
    async fn handle(&self, event: &Event) {
        if event.event_type != mcpstore::events::types::EventKind::McpToolsChanged.as_str() {
            return;
        }
        let Some(catalog) = self.catalog.upgrade() else {
            return;
        };
        if let Some(instance_id) = catalog.instance_id {
            // Same broadcast rule as the notification forwarder: a payload
            // without a parseable instanceId invalidates every mount.
            if let Some(changed_instance) = event
                .payload
                .get("instanceId")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<InstanceId>().ok())
            {
                if changed_instance != instance_id {
                    return;
                }
            }
        }
        // A service set change (mount build, add/remove) invalidates
        // membership: the discovery columns are stale now, not at the next
        // search. Tool-level changes only dirty the snapshot.
        if event.payload.get("reason").and_then(Value::as_str) == Some("route_changed")
            && event.payload.get("kind").and_then(Value::as_str) == Some("service")
        {
            catalog.clear_discovery_columns(&[
                EntryKind::Prompt,
                EntryKind::Resource,
                EntryKind::ResourceTemplate,
            ]);
        }
        catalog.invalidate();
        tokio::spawn(async move {
            let _ = catalog.ensure().await;
        });
    }

    fn is_alive(&self) -> bool {
        self.catalog.strong_count() > 0
    }
}

/// Upstream prompt/resource catalog events clear the affected discovery
/// columns immediately. (The read-time fingerprint check would catch these
/// changes too; a local event just clears without waiting for a search.)
/// Same weak-catalog lifetime as CatalogInvalidator.
#[derive(Debug)]
struct DiscoveryInvalidator {
    catalog: std::sync::Weak<GatewayCatalog>,
    event_kind: &'static str,
    kinds: &'static [EntryKind],
}

#[async_trait::async_trait]
impl EventHandler for DiscoveryInvalidator {
    async fn handle(&self, event: &Event) {
        if event.event_type != self.event_kind {
            return;
        }
        let Some(catalog) = self.catalog.upgrade() else {
            return;
        };
        if let Some(instance_id) = catalog.instance_id {
            // Same broadcast rule as CatalogInvalidator.
            if let Some(changed_instance) = event
                .payload
                .get("instanceId")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<InstanceId>().ok())
            {
                if changed_instance != instance_id {
                    return;
                }
            }
        }
        catalog.clear_discovery_columns(self.kinds);
    }

    fn is_alive(&self) -> bool {
        self.catalog.strong_count() > 0
    }
}

/// One projection defect found while building a gateway mount's tool surface.
/// Upstream data defects are isolated to their owner: the mount always
/// builds, defects surface here (panel) and at call time (structured
/// errors) — never as a broken tool list.
#[derive(Clone, Debug, serde::Serialize)]
pub(crate) enum ProjectionIssue {
    /// Service failed to connect at mount build; its tools are excluded.
    Down { service: String, reason: String },
    /// Tool payload malformed; the tool is skipped.
    SkippedTool {
        service: Option<String>,
        tool: Option<String>,
        reason: String,
    },
    /// `input_schema` missing or not an object; exposed with an empty-object
    /// fallback schema.
    DegradedTool { service: String, tool: String },
    /// A search helper was suppressed because a downstream tool owns the name.
    SearchHelperSuppressed { helper: String },
}

#[derive(Clone)]
pub(crate) struct GatewayServer {
    store: Arc<MCPStore>,
    scope: ScopeRef,
    instance_id: Option<InstanceId>,
    session_key: Option<String>,
    scope_label: String,
    /// Shared catalog: every server clone (one per streamable-http request
    /// factory call) reads and rebuilds through this one Arc.
    catalog: Arc<GatewayCatalog>,
    management: Arc<GatewayManagementTools>,
    /// Caller identity for this mount (`/mcp/<id>` segment); None = generic `/mcp`.
    caller: Option<String>,
    call_log: Arc<GatewayCallLog>,
    /// One shared budget for a logical tool call: catalog refresh, routing
    /// and execution spend it together, no phase resets it.
    tool_call_budget: std::time::Duration,
    /// Probe seam for the routing segment: the routing resolution sleeps this
    /// many milliseconds before touching the catalog, standing in for catalog
    /// work whose cost would otherwise be unmeasurable in-process. Production
    /// never sets it; zero leaves routing unmodified. Shared atomically so a
    /// mutation through one clone reaches every serving clone.
    routing_probe_delay_ms: Arc<std::sync::atomic::AtomicU64>,
    /// Client-cancellation registry for the stateless HTTP serving. rmcp
    /// drops cancelled-notification POSTs before any handler runs, so the
    /// router intercepts them and signals the matching call's watch channel,
    /// keyed by session marker + JSON-RPC request id. The FIRST in-flight
    /// registration per key owns it: a JSON-RPC id carries no disambiguation
    /// across concurrent requests (stateless posts share one session
    /// marker), so a later duplicate must not take over the key — it runs
    /// to natural completion and is not cancellable, which keeps the
    /// notification attributable to exactly one request. The u64 is the
    /// owning generation; the unregistering guard removes the entry only
    /// while it still belongs to its registrant. Server clones share this
    /// one Arc.
    in_flight: Arc<
        std::sync::Mutex<HashMap<String, (tokio::sync::watch::Sender<bool>, u64)>>,
    >,
    /// Monotonic generation handed to each successful registration; the
    /// guard compares it against the registry entry on exit so a stale
    /// guard can never evict a newer request's entry.
    cancellation_generation: Arc<std::sync::atomic::AtomicU64>,
}

/// Management tool families a mount can expose. Immutable per mount; one Arc
/// shared by the server dispatch and the catalog merge. Search helpers are
/// NOT a family: they live in the snapshot and activate per kind by the
/// catalog-size truth table.
#[derive(Default)]
pub(crate) struct GatewayManagementTools {
    session_state_tools: Arc<HashMap<String, Tool>>,
    tool_route_tools: Arc<HashMap<String, Tool>>,
    prompt_route_tools: Arc<HashMap<String, Tool>>,
    resource_route_tools: Arc<HashMap<String, Tool>>,
    openapi_tools: Arc<HashMap<String, Tool>>,
    service_tools: Arc<HashMap<String, Tool>>,
    kv_tools: Arc<HashMap<String, Tool>>,
}

/// Mount-owned discovery rows plus the change channel per-client listen
/// tasks watch to forward tools list-changed when the published helper set
/// moves.
pub(crate) struct SearchState {
    rows: std::sync::Mutex<DiscoveryRows>,
    changed: tokio::sync::watch::Sender<u64>,
    version: AtomicU64,
}

impl SearchState {
    fn new() -> Self {
        let (changed, _) = tokio::sync::watch::channel(0);
        Self {
            rows: std::sync::Mutex::new(DiscoveryRows::default()),
            changed,
            version: AtomicU64::new(0),
        }
    }

    pub(in crate::gateway) fn rows(&self) -> DiscoveryRows {
        self.rows.lock().unwrap().clone()
    }

    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn notify(&self) {
        let version = self.version.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.changed.send(version);
    }
}

/// Authority snapshot taken before a native catalog list: the
/// deterministic fingerprint of membership and shaping routes. The list
/// result may only publish while it still matches.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DiscoveryCapture {
    fingerprint: u64,
}

/// One served catalog state: bindings for the call path, merged+sorted tools
/// for tools/list, and the currently active search helpers.
#[derive(Clone)]
pub(crate) struct CatalogSnapshot {
    bindings: HashMap<String, ToolBinding>,
    tools: Vec<Tool>,
    /// Active subset of the three search helper definitions, in declaration
    /// order. Business bindings always win their names (suppressed at merge).
    search_helpers: Vec<Tool>,
    /// Search entries derived from the bindings — rebuilt with the snapshot,
    /// never re-derived per search call.
    tool_entries: Arc<[Entry]>,
}

/// The tool catalog of one mount. The snapshot is built at mount build and
/// swapped by single-flight rebuilds; invalidation comes from local
/// `McpToolsChanged` events (tool syncs, route writes) and from a
/// call-path lookup miss (detailed in the handler). Readers always clone the
/// current Arc — a rebuild in flight never blocks them.
pub(crate) struct GatewayCatalog {
    // Rebuild inputs, frozen per mount.
    store: Arc<MCPStore>,
    scope: ScopeRef,
    instance_id: Option<InstanceId>,
    session_key: Option<String>,
    management: Arc<GatewayManagementTools>,
    /// Whether this mount allows search helpers at all (the expose flag
    /// interpreted as permission, not residency).
    search_enabled: bool,
    /// All three helper definitions when search is allowed; empty otherwise.
    search_helper_defs: Arc<HashMap<String, Tool>>,
    /// Discovered prompt/resource/template rows and the helper-set change
    /// channel.
    search: SearchState,
    /// Projection report, refreshed on every successful rebuild.
    projection: Arc<std::sync::Mutex<Vec<ProjectionIssue>>>,
    /// Current snapshot.
    snapshot: std::sync::RwLock<Arc<CatalogSnapshot>>,
    /// Generation of the last successful rebuild. Only the rebuild gate's
    /// owner advances this; a concurrent invalidate cannot be cleared.
    published: AtomicU64,
    /// Single-flight rebuild gate: concurrent refreshers queue on one rebuild
    /// instead of stampeding the upstreams.
    rebuild_gate: tokio::sync::Mutex<()>,
    /// Requested generation.
    generation: AtomicU64,
    /// Completed rebuilds since mount build (health observability).
    rebuilds: AtomicU64,
}

/// Merge downstream bindings with the mount's management tool families into
/// the served tools list, then fold in the activated search helpers. A
/// management tool colliding with a downstream name cannot build the surface
/// (the same rule at mount build and at rebuild); a search helper colliding
/// is suppressed instead — the business tool owns the name, recorded as a
/// projection issue. Returns the merged tools list, the helpers that
/// survived, and any suppression issues.
fn merged_tools(
    bindings: &HashMap<String, ToolBinding>,
    management: &GatewayManagementTools,
    search_helpers: &[Tool],
) -> Result<(Vec<Tool>, Vec<Tool>, Vec<ProjectionIssue>), String> {
    let families = [
        &management.session_state_tools,
        &management.tool_route_tools,
        &management.prompt_route_tools,
        &management.resource_route_tools,
        &management.openapi_tools,
        &management.service_tools,
        &management.kv_tools,
    ];
    for family in &families {
        for tool_name in family.keys() {
            if bindings.contains_key(tool_name) {
                return Err(format!(
                    "MCPStore management tool collides with a downstream tool, cannot build the gateway MCP surface: tool={tool_name}"
                ));
            }
        }
    }
    let mut issues = Vec::new();
    let mut helpers = Vec::new();
    for helper in search_helpers {
        if bindings.contains_key(helper.name.as_ref()) {
            issues.push(ProjectionIssue::SearchHelperSuppressed {
                helper: helper.name.to_string(),
            });
        } else {
            helpers.push(helper.clone());
        }
    }
    let mut tools: Vec<Tool> = bindings
        .values()
        .map(|binding| binding.tool.clone())
        .collect();
    for family in &families {
        tools.extend(family.values().cloned());
    }
    tools.extend(helpers.iter().cloned());
    tools.sort_by(|left, right| left.name.cmp(&right.name));
    Ok((tools, helpers, issues))
}

impl GatewayCatalog {
    #[allow(clippy::too_many_arguments)]
    fn new(
        store: Arc<MCPStore>,
        scope: ScopeRef,
        instance_id: Option<InstanceId>,
        session_key: Option<String>,
        management: Arc<GatewayManagementTools>,
        search_enabled: bool,
        search_helper_defs: Arc<HashMap<String, Tool>>,
        snapshot: CatalogSnapshot,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            scope,
            instance_id,
            session_key,
            management,
            search_enabled,
            search_helper_defs,
            search: SearchState::new(),
            projection: Arc::new(std::sync::Mutex::new(Vec::new())),
            snapshot: std::sync::RwLock::new(Arc::new(snapshot)),
            published: AtomicU64::new(0),
            rebuild_gate: tokio::sync::Mutex::const_new(()),
            generation: AtomicU64::new(0),
            rebuilds: AtomicU64::new(0),
        })
    }

    /// Build the served snapshot: merged tools plus the active search
    /// helpers, computed from the activation truth table over the given
    /// bindings and discovery rows. Returns the snapshot and any helper
    /// suppression issues for the projection report.
    fn build_snapshot(
        bindings: HashMap<String, ToolBinding>,
        management: &GatewayManagementTools,
        search_enabled: bool,
        search_helper_defs: &HashMap<String, Tool>,
        rows: &DiscoveryRows,
    ) -> Result<(CatalogSnapshot, Vec<ProjectionIssue>), String> {
        let tool_keys: std::collections::BTreeSet<String> = bindings.keys().cloned().collect();
        let names = active_helper_names(search_enabled, &tool_keys, rows);
        let activated: Vec<Tool> = names
            .iter()
            .map(|name| search_helper_defs[*name].clone())
            .collect();
        let (tools, helpers, issues) = merged_tools(&bindings, management, &activated)?;
        let tool_entries: Arc<[Entry]> =
            entries_from_tools(bindings.values().map(|binding| &binding.tool)).into();
        Ok((
            CatalogSnapshot {
                bindings,
                tools,
                search_helpers: helpers,
                tool_entries,
            },
            issues,
        ))
    }

    /// Blank catalog for tests: nothing downstream, nothing merged.
    #[cfg(test)]
    pub(crate) fn blank(
        store: Arc<MCPStore>,
        scope: ScopeRef,
        instance_id: Option<InstanceId>,
        session_key: Option<String>,
    ) -> Arc<Self> {
        Self::new(
            store,
            scope,
            instance_id,
            session_key,
            Arc::new(GatewayManagementTools::default()),
            false,
            Arc::new(HashMap::new()),
            CatalogSnapshot {
                bindings: HashMap::new(),
                tools: Vec::new(),
                search_helpers: Vec::new(),
                tool_entries: Vec::new().into(),
            },
        )
    }

    pub(crate) fn current(&self) -> Arc<CatalogSnapshot> {
        Arc::clone(&self.snapshot.read().unwrap())
    }

    pub(crate) fn search_allowed(&self) -> bool {
        self.search_enabled
    }

    pub(in crate::gateway) fn search_rows(&self) -> DiscoveryRows {
        self.search.rows()
    }

    pub(crate) fn subscribe_tool_list_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.search.subscribe()
    }

    pub(crate) fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        // The tools column is unprovable until a valid new snapshot
        // publishes; prompt/resource rows keep their own validity.
        self.refresh_helpers(false);
    }

    /// Authority snapshot to take before a native catalog list: the
    /// deterministic fingerprint of membership and shaping routes.
    async fn discovery_capture(&self) -> Result<DiscoveryCapture, BoxErr> {
        Ok(DiscoveryCapture {
            fingerprint: self.discovery_fingerprint().await?,
        })
    }

    /// Deterministic fingerprint of everything that shapes the prompt/
    /// resource projection: view identity, authoritative membership, and the
    /// service/prompt/resource/template route families. Route writes that
    /// skip events (and cross-process changes) are caught here at read time —
    /// never by serving stale rows. Tool routes ride the tools event chain
    /// and don't belong in this fingerprint.
    async fn discovery_fingerprint(&self) -> Result<u64, BoxErr> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        format!(
            "scope={:?} instance={:?} session={:?}",
            self.scope, self.instance_id, self.session_key
        )
        .hash(&mut hasher);
        let members: Vec<(InstanceId, String)> =
            if let Some(session_key) = self.session_key.as_deref() {
                self.store
                    .session_instance_ids(session_key)
                    .await?
                    .into_iter()
                    .map(|instance_id| (instance_id, String::new()))
                    .collect()
            } else if let Some(instance_id) = self.instance_id {
                vec![(instance_id, String::new())]
            } else {
                self.store
                    .list_scope_instances(&self.scope)
                    .await?
                    .into_iter()
                    .map(|instance| (instance.instance_id, instance.service_name))
                    .collect()
            };
        members.hash(&mut hasher);
        // Serialization is the stable projection of each rule set; owned
        // values never fail it, so an encode error can only mean a poisoned
        // store — treated as "unknown" via the error return.
        for rule in self.store.list_service_routes_lenient().await? {
            serde_json::to_string(&rule)
                .map_err(|error| -> BoxErr { error.to_string().into() })?
                .hash(&mut hasher);
        }
        for rule in self.store.list_prompt_routes().await? {
            serde_json::to_string(&rule)
                .map_err(|error| -> BoxErr { error.to_string().into() })?
                .hash(&mut hasher);
        }
        for rule in self.store.list_resource_routes().await? {
            serde_json::to_string(&rule)
                .map_err(|error| -> BoxErr { error.to_string().into() })?
                .hash(&mut hasher);
        }
        for rule in self.store.list_resource_template_routes().await? {
            serde_json::to_string(&rule)
                .map_err(|error| -> BoxErr { error.to_string().into() })?
                .hash(&mut hasher);
        }
        Ok(hasher.finish())
    }

    /// Publish one discovery column captured from a completed native catalog
    /// list. The authority fingerprint must be unchanged — a capture taken
    /// under another membership or route set is dropped. The tool projection
    /// generation is no concern here: prompt and resource rows carry their
    /// own validity, and a refresh landing mid-list (a service reaching
    /// Running while a client is listing) must not lose the page — nothing
    /// lists it again. When the effective helper set moves, the snapshot is
    /// swapped and listen tasks are poked to forward tools list-changed.
    async fn publish_discovery(
        &self,
        capture: DiscoveryCapture,
        kind: EntryKind,
        entries: std::sync::Arc<[Entry]>,
    ) {
        let fingerprint = match self.discovery_fingerprint().await {
            Ok(fingerprint) => fingerprint,
            Err(error) => {
                tracing::debug!(
                    kind = kind.as_str(),
                    %error,
                    "authority read failed after native catalog list; discovery rows dropped"
                );
                return;
            }
        };
        if fingerprint != capture.fingerprint {
            tracing::debug!(
                kind = kind.as_str(),
                "authority changed during the catalog list; discovery rows dropped"
            );
            return;
        }
        {
            let mut rows = self.search.rows.lock().unwrap();
            match kind {
                EntryKind::Prompt => {
                    rows.prompts = Some(entries);
                    rows.prompt_fingerprint = fingerprint;
                }
                EntryKind::Resource => {
                    rows.resources = Some(entries);
                    rows.resource_fingerprint = fingerprint;
                }
                EntryKind::ResourceTemplate => {
                    rows.templates = Some(entries);
                    rows.resource_fingerprint = fingerprint;
                }
                EntryKind::Tool => {
                    unreachable!("tool rows come from the snapshot, never discovery sampling")
                }
            }
        }
        self.refresh_helpers(true);
    }

    /// Re-verify a column's authority fingerprint at search execution. A
    /// mismatch (or failed authority read) clears the column — the helper
    /// reports the kind unknown instead of serving rows it can no longer
    /// prove. Returns whether the rows are still valid.
    async fn verify_discovery_rows(&self, kinds: &[EntryKind]) -> bool {
        let fingerprint = match self.discovery_fingerprint().await {
            Ok(fingerprint) => fingerprint,
            Err(_) => {
                self.clear_discovery_columns(kinds);
                return false;
            }
        };
        let rows = self.search.rows();
        let valid = match kinds {
            [EntryKind::Prompt] => rows.prompt_fingerprint == fingerprint,
            [EntryKind::Resource]
            | [EntryKind::ResourceTemplate]
            | [EntryKind::Resource, EntryKind::ResourceTemplate] => {
                rows.resource_fingerprint == fingerprint
            }
            _ => unreachable!("search execution verifies prompt or resource columns only"),
        };
        if valid {
            true
        } else {
            tracing::debug!(
                kinds = ?kinds,
                "discovery authority changed since capture; clearing columns"
            );
            self.clear_discovery_columns(kinds);
            false
        }
    }

    /// Mark columns unknown and recompute the helper set.
    fn clear_discovery_columns(&self, kinds: &[EntryKind]) {
        {
            let mut rows = self.search.rows.lock().unwrap();
            for kind in kinds {
                match kind {
                    EntryKind::Prompt => rows.prompts = None,
                    EntryKind::Resource => rows.resources = None,
                    EntryKind::ResourceTemplate => rows.templates = None,
                    EntryKind::Tool => {
                        unreachable!("tool rows come from the snapshot, never discovery sampling")
                    }
                }
            }
        }
        self.refresh_helpers(true);
    }

    /// Recompute the active helper set against the current bindings + rows
    /// and swap the snapshot when it moved. `tools_provable=false` (the dirty
    /// window between invalidation and the next valid snapshot) suspends the
    /// tools helper only. Bindings are frozen since the last successful
    /// merge, so passing an empty key set cannot miss a collision the build
    /// didn't already record.
    fn refresh_helpers(&self, tools_provable: bool) -> bool {
        let snapshot = self.current();
        let rows = self.search.rows();
        let tool_keys: std::collections::BTreeSet<String> = if tools_provable {
            snapshot.bindings.keys().cloned().collect()
        } else {
            std::collections::BTreeSet::new()
        };
        let names = active_helper_names(self.search_enabled, &tool_keys, &rows);
        let helpers: Vec<Tool> = names
            .iter()
            .map(|name| self.search_helper_defs[*name].clone())
            .collect();
        let (tools, helpers, issues) = merged_tools(&snapshot.bindings, &self.management, &helpers)
            .expect("management families validated at the last build; bindings are unchanged");
        // The suppression set rides the projection report: a helper that a
        // business tool renamed out of the surface stays visible as a defect,
        // even when the kept helper set itself is unchanged.
        if !issues.is_empty() {
            if let Ok(mut report) = self.projection.lock() {
                report.retain(|issue| {
                    !matches!(issue, ProjectionIssue::SearchHelperSuppressed { .. })
                });
                report.extend(issues);
            }
        }
        let kept: Vec<&str> = helpers.iter().map(|tool| tool.name.as_ref()).collect();
        let current: Vec<&str> = snapshot
            .search_helpers
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect();
        if current == kept {
            return false;
        }
        *self.snapshot.write().unwrap() = Arc::new(CatalogSnapshot {
            bindings: snapshot.bindings.clone(),
            tools,
            search_helpers: helpers,
            tool_entries: snapshot.tool_entries.clone(),
        });
        self.search.notify();
        true
    }

    pub(crate) fn rebuild_count(&self) -> u64 {
        self.rebuilds.load(Ordering::Relaxed)
    }

    /// Re-evaluate committed data without withdrawing live helpers mid-build.
    pub(crate) async fn refresh_projection(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        self.ensure().await;
    }

    pub(crate) async fn ensure(&self) -> Arc<CatalogSnapshot> {
        if self.published.load(Ordering::Acquire) != self.generation.load(Ordering::Acquire) {
            let _gate = self.rebuild_gate.lock().await;
            let target = self.generation.load(Ordering::Acquire);
            if self.published.load(Ordering::Acquire) != target {
                match self.rebuild().await {
                    Ok(()) => {
                        self.published.store(target, Ordering::Release);
                        self.rebuilds.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(error) => tracing::warn!(%error, "gateway catalog rebuild failed; serving last-good snapshot"),
                }
            }
        }
        self.current()
    }

    /// Rebuild and swap the snapshot. The caller holds the rebuild gate.
    /// Discovery rows survive: they carry their own fingerprints, and the
    /// fresh snapshot recomputes the helper set against them.
    async fn rebuild(&self) -> Result<(), BoxErr> {
        let (bindings, mut projection) = transport::build_tool_bindings(
            &self.store,
            &self.scope,
            self.instance_id,
            self.session_key.as_deref(),
        )
        .await?;
        let rows = self.search.rows();
        let (snapshot, suppression) = Self::build_snapshot(
            bindings,
            &self.management,
            self.search_enabled,
            &self.search_helper_defs,
            &rows,
        )
        .map_err(BoxErr::from)?;
        projection.extend(suppression);
        if let Ok(mut report) = self.projection.lock() {
            *report = projection;
        }
        let mut current = self.snapshot.write().unwrap();
        let changed = current.tools != snapshot.tools;
        *current = Arc::new(snapshot);
        if changed {
            self.search.notify();
        }
        Ok(())
    }

    /// Live bindings for a session key that differs from the mount's own — a
    /// call naming its own business session key sees a different tool surface
    /// than the mount snapshot. Session tool lists are dynamic by contract,
    /// so this never serves from the snapshot.
    async fn fresh_bindings(
        &self,
        session_key: Option<&str>,
    ) -> Result<HashMap<String, ToolBinding>, BoxErr> {
        let (bindings, _issues) =
            transport::build_tool_bindings(&self.store, &self.scope, self.instance_id, session_key)
                .await?;
        Ok(bindings)
    }
}

mod catalog;
mod fs_catalog;
pub(crate) mod guards;
mod handler;
mod history;
mod search;
mod tests;
mod tools;
mod transport;

pub(crate) use catalog::project_template_instance;
pub(crate) use fs_catalog::{
    catalog_digest, encode_fs_binding, FsBinding, FsCatalog, FsItem, FsKind, FS_BINDING_HEADER,
    FS_CATALOG_ROUTE,
};
pub(crate) use handler::call_left_pending;
pub(crate) use transport::{normalize_http_path, streamable_http_router};
