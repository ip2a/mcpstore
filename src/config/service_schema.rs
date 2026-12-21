use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

use crate::auth::{AuthConfig, AuthMethod};
use crate::identity::ScopeRef;

use super::merge_config;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum StartupPolicy {
    Manual,
    Lazy,
    OnStoreStart,
}

impl Default for StartupPolicy {
    fn default() -> Self {
        Self::Lazy
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicyKind {
    No,
    OnFailure,
    Always,
    UnlessStopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartPolicy {
    pub kind: RestartPolicyKind,
    pub max_retries: Option<i32>,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            kind: RestartPolicyKind::No,
            max_retries: None,
        }
    }
}

impl RestartPolicy {
    pub fn should_restart_after_failure(&self, attempts: i32) -> bool {
        match self.kind {
            RestartPolicyKind::No => false,
            RestartPolicyKind::OnFailure => {
                self.max_retries.map(|max| attempts <= max).unwrap_or(true)
            }
            RestartPolicyKind::Always | RestartPolicyKind::UnlessStopped => true,
        }
    }

    pub fn is_unless_stopped(&self) -> bool {
        self.kind == RestartPolicyKind::UnlessStopped
    }
}

impl Serialize for RestartPolicy {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let value = match (self.kind.clone(), self.max_retries) {
            (RestartPolicyKind::No, _) => "no".to_string(),
            (RestartPolicyKind::OnFailure, Some(max)) => format!("on-failure:{max}"),
            (RestartPolicyKind::OnFailure, None) => "on-failure".to_string(),
            (RestartPolicyKind::Always, _) => "always".to_string(),
            (RestartPolicyKind::UnlessStopped, _) => "unless-stopped".to_string(),
        };
        serializer.serialize_str(&value)
    }
}

impl<'de> Deserialize<'de> for RestartPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        parse_restart_policy(&value).map_err(serde::de::Error::custom)
    }
}

fn parse_restart_policy(value: &str) -> Result<RestartPolicy, String> {
    match value {
        "no" => Ok(RestartPolicy::default()),
        "on-failure" => Ok(RestartPolicy {
            kind: RestartPolicyKind::OnFailure,
            max_retries: None,
        }),
        "always" => Ok(RestartPolicy {
            kind: RestartPolicyKind::Always,
            max_retries: None,
        }),
        "unless-stopped" => Ok(RestartPolicy {
            kind: RestartPolicyKind::UnlessStopped,
            max_retries: None,
        }),
        _ if value.starts_with("on-failure:") => {
            let max = value
                .trim_start_matches("on-failure:")
                .parse::<i32>()
                .map_err(|_| format!("Invalid restart_policy value: {value}"))?;
            if max < 0 {
                return Err(format!("Invalid restart_policy value: {value}"));
            }
            Ok(RestartPolicy {
                kind: RestartPolicyKind::OnFailure,
                max_retries: Some(max),
            })
        }
        _ => Err(format!("Invalid restart_policy value: {value}")),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceLifecycleConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_policy: Option<StartupPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_policy: Option<RestartPolicy>,
    /// Keep the MCP client connection alive after use instead of tearing it down.
    /// `None` preserves the legacy ephemeral behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_alive: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceLifecycleDefaults {
    #[serde(default)]
    pub startup_policy: StartupPolicy,
    #[serde(default)]
    pub restart_policy: RestartPolicy,
    #[serde(default)]
    pub keep_alive: bool,
}

impl Default for ServiceLifecycleDefaults {
    fn default() -> Self {
        Self {
            startup_policy: StartupPolicy::Lazy,
            restart_policy: RestartPolicy::default(),
            keep_alive: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedServiceLifecycle {
    pub startup_policy: StartupPolicy,
    pub restart_policy: RestartPolicy,
    pub keep_alive: bool,
}

/// Client lifecycle handshake mode for an MCP service.
///
/// The default is [`HandshakeMode::Initialize`]: rmcp's `Auto` mode only falls
/// back from `server/discover` on `-32601`, so legacy servers that reject the
/// probe with other codes (`-32600`, `-32602`, session-middleware errors)
/// fail to connect. `Initialize` works with all deployed servers. Switch the
/// default back to `Auto` once rmcp resolves this (see rust-sdk issue #1040).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum HandshakeMode {
    /// Probe with `server/discover`, falling back to legacy `initialize`.
    /// Delegates compatibility handling to rmcp; opt-in for now because rmcp's
    /// fallback is too narrow for deployed legacy servers.
    Auto,
    /// Use `server/discover` only (MCP 2026-07-28 servers).
    Discover,
    /// Use the legacy `initialize` / `notifications/initialized` handshake.
    /// Compatible with all deployed servers; the current default.
    #[default]
    Initialize,
}

impl HandshakeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            HandshakeMode::Auto => "auto",
            HandshakeMode::Discover => "discover",
            HandshakeMode::Initialize => "initialize",
        }
    }
}

/// A pinned MCP protocol version for the client handshake. Absent = rmcp
/// negotiates its latest version; present = every handshake request pins this
/// exact version (validate it is one rmcp knows, so a typo fails at config
/// parse time instead of surfacing as a connect failure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolVersionPin(String);

impl ProtocolVersionPin {
    /// Protocol versions rmcp knows, newest first.
    pub const KNOWN: &'static [&'static str] = &[
        "2026-07-28",
        "2025-11-25",
        "2025-06-18",
        "2025-03-26",
        "2024-11-05",
    ];

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the pinned version still carries the legacy `initialize`
    /// handshake. `2026-07-28` moved the lifecycle into per-request `_meta`
    /// and cannot be paired with the Initialize handshake mode.
    pub fn has_initialize(&self) -> bool {
        self.0 != "2026-07-28"
    }
}

impl std::fmt::Display for ProtocolVersionPin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for ProtocolVersionPin {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ProtocolVersionPin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        if !Self::KNOWN.contains(&value.as_str()) {
            return Err(serde::de::Error::custom(format!(
                "unknown protocol_version '{value}'; known versions: {}",
                Self::KNOWN.join(", ")
            )));
        }
        Ok(Self(value))
    }
}

/// Runtime selected for an MCP tool/resource execution.
///
/// This is deliberately separate from node mode: a DataPlane may still execute
/// locally, while a ControlPlane may execute through its daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Runtime {
    Local,
    Daemon,
}

impl std::fmt::Display for Runtime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local => write!(formatter, "local"),
            Self::Daemon => write!(formatter, "daemon"),
        }
    }
}

impl std::str::FromStr for Runtime {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "local" => Ok(Self::Local),
            "daemon" => Ok(Self::Daemon),
            _ => Err(format!(
                "invalid runtime '{value}'; expected local or daemon"
            )),
        }
    }
}

impl Serialize for Runtime {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Runtime {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

/// The runtime that carries an MCP request: local process or a daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSelection {
    pub runtime: Runtime,
}

impl RuntimeSelection {
    pub fn runtime(runtime: Runtime) -> Self {
        Self { runtime }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpStoreExtension {
    pub scopes: ScopeDeclarations,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<ServiceLifecycleConfig>,
    /// Client lifecycle handshake mode. Defaults to `initialize` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handshake_mode: Option<HandshakeMode>,
    /// Pinned MCP protocol version for the client handshake. Absent = rmcp
    /// negotiates its latest supported version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<ProtocolVersionPin>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub revision: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScopeDeclarations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<ScopeDescriptor>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub agents: HashMap<String, ScopeDescriptor>,
}

impl ScopeDeclarations {
    pub fn store_only() -> Self {
        Self {
            store: Some(ScopeDescriptor::default()),
            agents: HashMap::new(),
        }
    }

    pub fn descriptor(&self, scope: &ScopeRef) -> Option<&ScopeDescriptor> {
        match scope {
            ScopeRef::Store => self.store.as_ref(),
            ScopeRef::Agent { agent_id } => self.agents.get(agent_id),
        }
    }

    pub fn descriptor_mut(&mut self, scope: &ScopeRef) -> Option<&mut ScopeDescriptor> {
        match scope {
            ScopeRef::Store => self.store.as_mut(),
            ScopeRef::Agent { agent_id } => self.agents.get_mut(agent_id),
        }
    }

    pub fn scopes(&self) -> Vec<ScopeRef> {
        let mut scopes = Vec::with_capacity(self.agents.len() + usize::from(self.store.is_some()));
        if self.store.is_some() {
            scopes.push(ScopeRef::Store);
        }
        let mut agent_ids = self.agents.keys().cloned().collect::<Vec<_>>();
        agent_ids.sort();
        scopes.extend(
            agent_ids
                .into_iter()
                .map(|agent_id| ScopeRef::Agent { agent_id }),
        );
        scopes
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScopeDescriptor {
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<ServiceLifecycleConfig>,
    /// Optional handshake-mode override applied to the service definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handshake_mode: Option<HandshakeMode>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub revision: u64,
    /// Monotone write generation for this binding, taken from the shared
    /// `binding_generations` counter at declare time. Unlike `revision`
    /// (which restarts at 1 when the descriptor is deleted), a generation is
    /// never reused across delete, rebuild or restart — a queued unbind
    /// fences on it, so a stale request cannot act on a rebuilt binding.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub generation: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "AuthConfig::is_none")]
    pub auth: AuthConfig,
    /// User-selected authentication method (Auto / none / bearer / OAuth /
    /// client credentials). Persisted intent that survives a login: an
    /// `auto` service keeps `auth_method: auto` even after the login
    /// materializes an OAuth grant in `auth`. Absent = Auto.
    #[serde(default, skip_serializing_if = "AuthMethod::is_auto")]
    pub auth_method: AuthMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(
        rename = "workingDir",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "_mcpstore", default, skip_serializing_if = "Option::is_none")]
    pub mcpstore: Option<McpStoreExtension>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ServerConfig {
    pub fn infer_transport(&self) -> &str {
        if let Some(ref transport) = self.transport {
            return transport.as_str();
        }
        if self.url.is_some() {
            "streamable-http"
        } else if self.command.is_some() {
            "stdio"
        } else {
            "unknown"
        }
    }

    /// Resolved client handshake mode, defaulting to [`HandshakeMode::Initialize`].
    pub fn handshake_mode(&self) -> HandshakeMode {
        self.mcpstore
            .as_ref()
            .and_then(|extension| extension.handshake_mode)
            .unwrap_or_default()
    }

    /// Pinned MCP protocol version for the client handshake, if configured.
    pub fn protocol_version(&self) -> Option<&ProtocolVersionPin> {
        self.mcpstore
            .as_ref()
            .and_then(|extension| extension.protocol_version.as_ref())
    }

    pub fn resolved_lifecycle(
        &self,
        defaults: &ServiceLifecycleDefaults,
    ) -> ResolvedServiceLifecycle {
        self.resolved_lifecycle_for_scope(&ScopeRef::Store, defaults)
    }

    pub fn resolved_lifecycle_for_scope(
        &self,
        scope: &ScopeRef,
        defaults: &ServiceLifecycleDefaults,
    ) -> ResolvedServiceLifecycle {
        let definition_lifecycle = self
            .mcpstore
            .as_ref()
            .and_then(|extension| extension.lifecycle.as_ref());
        let scopes = self.scopes();
        let scope_lifecycle = scopes
            .descriptor(scope)
            .and_then(|descriptor| descriptor.lifecycle.as_ref());
        ResolvedServiceLifecycle {
            startup_policy: scope_lifecycle
                .and_then(|value| value.startup_policy.clone())
                .or_else(|| definition_lifecycle.and_then(|value| value.startup_policy.clone()))
                .unwrap_or_else(|| defaults.startup_policy.clone()),
            restart_policy: scope_lifecycle
                .and_then(|value| value.restart_policy.clone())
                .or_else(|| definition_lifecycle.and_then(|value| value.restart_policy.clone()))
                .unwrap_or_else(|| defaults.restart_policy.clone()),
            keep_alive: scope_lifecycle
                .and_then(|value| value.keep_alive)
                .or_else(|| definition_lifecycle.and_then(|value| value.keep_alive))
                .unwrap_or(defaults.keep_alive),
        }
    }

    pub fn scopes(&self) -> ScopeDeclarations {
        self.mcpstore
            .as_ref()
            .map(|extension| extension.scopes.clone())
            .unwrap_or_else(ScopeDeclarations::store_only)
    }

    pub fn base_config(&self) -> Map<String, Value> {
        let mut value =
            serde_json::to_value(self).expect("ServerConfig serialization must succeed");
        let object = value
            .as_object_mut()
            .expect("ServerConfig must serialize as a JSON object");
        object.remove("_mcpstore");
        object.clone()
    }

    pub fn effective_config(&self, scope: &ScopeRef) -> Result<Map<String, Value>, String> {
        let scopes = self.scopes();
        let descriptor = scopes
            .descriptor(scope)
            .ok_or_else(|| format!("scope {scope:?} is not declared"))?;
        let effective = merge_config(&self.base_config(), &descriptor.config);
        serde_json::from_value::<Self>(Value::Object(effective.clone()))
            .map_err(|error| format!("effective config cannot be decoded: {error}"))?;
        Ok(effective)
    }

    pub fn transport_config(&self, scope: &ScopeRef) -> Result<Self, String> {
        let effective = self.effective_config(scope)?;
        let mut config: Self = serde_json::from_value(Value::Object(effective))
            .map_err(|error| format!("effective config cannot be decoded: {error}"))?;
        config.mcpstore = None;
        Ok(config)
    }

    pub fn validate_structure(&self) -> Result<(), String> {
        let scopes = self.scopes();
        for agent_id in scopes.agents.keys() {
            if agent_id.trim().is_empty() {
                return Err("scopes.agents contains an empty agent id".to_string());
            }
        }
        Ok(())
    }

    pub fn definition_revision(&self) -> u64 {
        self.mcpstore
            .as_ref()
            .map(|extension| extension.revision.max(1))
            .unwrap_or(1)
    }

    pub fn scope_revision(&self, scope: &ScopeRef) -> Option<u64> {
        self.scopes()
            .descriptor(scope)
            .map(|descriptor| descriptor.revision.max(1))
    }

    pub fn ensure_native_scopes(&mut self) {
        if self.mcpstore.is_none() {
            self.mcpstore = Some(McpStoreExtension {
                scopes: ScopeDeclarations::store_only(),
                lifecycle: None,
                handshake_mode: None,
                protocol_version: None,
                revision: 1,
                extra: Map::new(),
            });
        }
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}
