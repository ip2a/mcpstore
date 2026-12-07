use serde::{Deserialize, Serialize};

use crate::config::{HandshakeMode, ScopeDeclarations, ServiceLifecycleConfig};
use crate::identity::{InstanceId, ScopeRef};
use crate::registry::{ConfigRevision, ServiceDefinition, ServiceInstance};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvHealthReport {
    pub namespace: String,
    pub store: String,
    pub entities: Vec<String>,
    pub relations: Vec<String>,
    pub states: Vec<String>,
    pub events: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServiceDefinitionEntity {
    pub service_name: String,
    pub base_config: serde_json::Map<String, serde_json::Value>,
    pub scopes: ScopeDeclarations,
    pub lifecycle: Option<ServiceLifecycleConfig>,
    pub handshake_mode: Option<HandshakeMode>,
    pub protocol_version: Option<crate::config::ProtocolVersionPin>,
    pub metadata: serde_json::Map<String, serde_json::Value>,
    pub base_revision: u64,
    pub added_time: i64,
}

impl From<&ServiceDefinition> for ServiceDefinitionEntity {
    fn from(definition: &ServiceDefinition) -> Self {
        Self {
            service_name: definition.service_name.clone(),
            base_config: definition.base_config.clone(),
            scopes: definition.scopes.clone(),
            lifecycle: definition.lifecycle.clone(),
            handshake_mode: definition.handshake_mode,
            protocol_version: definition.protocol_version.clone(),
            metadata: definition.metadata.clone(),
            base_revision: definition.base_revision,
            added_time: definition.added_time,
        }
    }
}

impl From<ServiceInstanceEntity> for ServiceInstance {
    fn from(entity: ServiceInstanceEntity) -> Self {
        Self {
            instance_id: entity.instance_id,
            service_name: entity.service_name,
            scope: entity.scope,
            transport: entity.transport,
            url: entity.url,
            command: entity.command,
            tools: Vec::new(),
            effective_config: entity.effective_config,
            config_revision: entity.config_revision,
            applied_config_revision: entity.applied_config_revision,
            added_time: entity.added_time,
        }
    }
}

impl From<ServiceDefinitionEntity> for ServiceDefinition {
    fn from(entity: ServiceDefinitionEntity) -> Self {
        Self {
            service_name: entity.service_name,
            base_config: entity.base_config,
            scopes: entity.scopes,
            lifecycle: entity.lifecycle,
            handshake_mode: entity.handshake_mode,
            protocol_version: entity.protocol_version,
            metadata: entity.metadata,
            base_revision: entity.base_revision,
            added_time: entity.added_time,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServiceInstanceEntity {
    pub instance_id: InstanceId,
    pub service_name: String,
    pub scope: ScopeRef,
    pub transport: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub effective_config: serde_json::Map<String, serde_json::Value>,
    pub config_revision: ConfigRevision,
    pub applied_config_revision: Option<ConfigRevision>,
    pub added_time: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolEntity {
    pub instance_id: InstanceId,
    pub service_name: String,
    pub scope: ScopeRef,
    pub tool_name: String,
    #[serde(default)]
    pub title: Option<String>,
    pub description: String,
    pub input_schema: serde_json::Value,
    #[serde(default)]
    pub output_schema: Option<serde_json::Value>,
    #[serde(default)]
    pub annotations: Option<serde_json::Value>,
    #[serde(default)]
    pub icons: Option<serde_json::Value>,
    #[serde(default)]
    pub meta: Option<serde_json::Value>,
    pub created_time: i64,
    pub tool_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgentEntity {
    pub agent_id: String,
    pub created_time: i64,
    pub last_active: i64,
}

/// Cross-panel tool-call request: written by the data panel; the control panel's ChangeFeed wakes and atomically claims it (claim)
/// then executes locally. Claiming is at-most-once; tool calls aren't guaranteed idempotent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequestEntity {
    pub request_id: String,
    pub panel_id: String,
    pub instance_id: InstanceId,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub deadline_unix_ms: i64,
}

/// Cross-panel tool-call response: written by the control panel, deleted when the data panel reads it; 5-minute TTL safety cleanup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallResponseEntity {
    pub request_id: String,
    pub panel_id: String,
    pub result: Option<crate::transport::ToolCallResult>,
    pub error: Option<ToolCallResponseError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallResponseError {
    /// FailureCode as the field type directly: serde round-trips with no string encode/decode and no silent downgrade.
    pub code: crate::error::FailureCode,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionEntity {
    pub session_key: String,
    pub session_id: String,
    pub scope: SessionScope,
    pub agent_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_active: i64,
    pub lease_seconds: Option<i64>,
    pub expires_at: Option<i64>,
    pub version: u64,
    #[serde(default)]
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    Store,
    Agent,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InstanceRelationItem {
    pub instance_id: InstanceId,
    pub service_name: String,
    pub scope: ScopeRef,
    pub established_time: i64,
    pub last_access: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct AgentInstanceRelation {
    pub instances: Vec<InstanceRelationItem>,
    #[serde(default)]
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InstanceToolRelation {
    pub instance_id: InstanceId,
    pub service_name: String,
    pub scope: ScopeRef,
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionServiceRelation {
    pub session_key: String,
    #[serde(default)]
    pub services: Vec<SessionServiceItem>,
    pub updated_at: i64,
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionServiceItem {
    pub instance_id: InstanceId,
    pub service_name: String,
    pub scope: ScopeRef,
    pub bound_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionToolVisibility {
    pub session_key: String,
    pub mode: ToolVisibilityMode,
    #[serde(default)]
    pub tools: Vec<SessionToolItem>,
    pub updated_at: i64,
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionToolItem {
    pub instance_id: InstanceId,
    pub service_name: String,
    pub scope: ScopeRef,
    pub tool_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContextToolVisibilityState {
    pub context_key: String,
    pub instance_id: InstanceId,
    pub service_name: String,
    pub scope: ScopeRef,
    pub mode: ToolVisibilityMode,
    #[serde(default)]
    pub tools: Vec<SessionToolItem>,
    pub updated_at: i64,
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolPreferenceState {
    pub context_key: String,
    pub instance_id: InstanceId,
    pub service_name: String,
    pub scope: ScopeRef,
    pub tool_name: String,
    #[serde(default)]
    pub preferences: serde_json::Map<String, serde_json::Value>,
    pub updated_at: i64,
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenApiImportContextState {
    pub last_service_name: String,
    pub updated_at: i64,
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ToolVisibilityMode {
    Allowlist,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionStatusState {
    pub session_key: String,
    pub status: SessionStatus,
    pub updated_at: i64,
    pub version: u64,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionStateData {
    pub session_key: String,
    #[serde(default)]
    pub values: serde_json::Map<String, serde_json::Value>,
    pub updated_at: i64,
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionContextState {
    pub context_key: String,
    pub active_session_key: Option<String>,
    pub auto_session_key: Option<String>,
    pub updated_at: i64,
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolArgumentRoute {
    pub original_name: String,
    pub new_name: Option<String>,
    pub hidden: bool,
    pub default_value: Option<serde_json::Value>,
    pub description: Option<String>,
    #[serde(default)]
    pub validation_schema: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolRouteSafetyPolicy {
    #[serde(default = "ToolRouteSafetyPolicy::default_reject_dangerous_argument_names")]
    pub reject_dangerous_argument_names: bool,
    #[serde(default = "ToolRouteSafetyPolicy::default_dangerous_argument_name_patterns")]
    pub dangerous_argument_name_patterns: Vec<String>,
}

impl Default for ToolRouteSafetyPolicy {
    fn default() -> Self {
        Self {
            reject_dangerous_argument_names: Self::default_reject_dangerous_argument_names(),
            dangerous_argument_name_patterns: Self::default_dangerous_argument_name_patterns(),
        }
    }
}

impl ToolRouteSafetyPolicy {
    fn default_reject_dangerous_argument_names() -> bool {
        true
    }

    fn default_dangerous_argument_name_patterns() -> Vec<String> {
        ["__", "eval", "exec", "import", "open", "file"]
            .into_iter()
            .map(str::to_string)
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Active,
    Closed,
    Expired,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionEvent {
    pub session_key: String,
    pub event_type: SessionEventType,
    pub occurred_at: i64,
    #[serde(default)]
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SessionEventType {
    Create,
    BindService,
    UnbindService,
    SetToolVisibility,
    SetState,
    DeleteState,
    ClearState,
    UpdateMetadata,
    Extend,
    Close,
    Expire,
    CallDenied,
}
