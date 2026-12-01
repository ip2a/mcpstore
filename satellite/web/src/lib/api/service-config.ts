import { api, buildQuery } from "./client"
import type {
  AddServiceInput,
  AgentItem,
  AuthFlow,
  AuthOperationResult,
  AuthStatus,
  AuthStatusView,
  AuthorizationStart,
  KvStoreName,
  KvReport,
  ConfigFilePayload,
  ConfigReport,
  ConfigRevision,
  DesiredState,
  DiagnosticsSettingsPayload,
  FailureInfo,
  FailurePhase,
  HandshakeMode,
  HealthState,
  LogSettingsPayload,
  McpServerCapabilities,
  McpServerMetadata,
  MetaPayload,
  PromptInfo,
  ReadinessReason,
  ReadinessStatus,
  RecoveryState,
  ResourceInfo,
  ResourceTemplateInfo,
  RuntimePhase,
  ScopeDescriptor,
  ScopeRef,
  ServiceAuthState,
  ServiceInstance,
  ServiceLifecycleConfig,
  ServiceRestartPolicy,
  ServiceStartupPolicy,
  ServiceState,
  SettingsPathsPayload,
  SettingsPayload,
  ToolAvailability,
  ToolInfo,
  ToolVisibilityFilter,
  ToolsStatus,
  UiLanguage,
  UpdateServiceScopeInput,
  UpdateSettingsPayload,
} from "../api"

export async function addService(input: AddServiceInput) {
  return addServiceFromConfig({
    name: input.name,
    scope: input.scope,
    config: buildServiceConfig(input),
    lifecycle: input.lifecycle,
  })
}

export async function addServiceFromConfig(input: {
  name: string
  scope: ScopeRef
  config: Record<string, unknown>
  lifecycle?: ServiceLifecycleConfig
  handshakeMode?: HandshakeMode
}) {
  const descriptor: ScopeDescriptor = {}
  const scopes =
    input.scope.type === "store"
      ? { store: descriptor }
      : { agents: { [input.scope.agent_id]: descriptor } }
  const existing =
    input.config._mcpstore && typeof input.config._mcpstore === "object"
      ? (input.config._mcpstore as Record<string, unknown>)
      : {}
  const payload = {
    ...input.config,
    _mcpstore: {
      ...existing,
      scopes,
      ...(input.lifecycle ? { lifecycle: input.lifecycle } : {}),
      ...(input.handshakeMode && input.handshakeMode !== "auto"
        ? { handshake_mode: input.handshakeMode }
        : {}),
    },
  }
  return api(`/services/${encodeURIComponent(input.name)}`, {
    method: "POST",
    body: JSON.stringify(payload),
  })
}

export async function declareAgentServiceScope(
  agentId: string,
  serviceName: string,
  descriptor: ScopeDescriptor = {},
) {
  return api(
    `/services/${encodeURIComponent(serviceName)}/scopes/agents/${encodeURIComponent(agentId)}`,
    {
      method: "PUT",
      body: JSON.stringify(descriptor),
    },
  )
}

export async function removeServiceScope(serviceName: string, scope: ScopeRef) {
  const path =
    scope.type === "store"
      ? `/services/${encodeURIComponent(serviceName)}/scopes/store`
      : `/services/${encodeURIComponent(serviceName)}/scopes/agents/${encodeURIComponent(scope.agent_id)}`
  return api(path, { method: "DELETE" })
}

export async function updateServiceScope(input: UpdateServiceScopeInput) {
  const descriptor: ScopeDescriptor = {
    config: input.config ?? buildServiceConfig(input),
    ...(input.lifecycle ? { lifecycle: input.lifecycle } : {}),
    ...(input.handshakeMode && input.handshakeMode !== "auto"
      ? { handshake_mode: input.handshakeMode }
      : {}),
  }
  const path =
    input.scope.type === "store"
      ? `/services/${encodeURIComponent(input.serviceName)}/scopes/store`
      : `/services/${encodeURIComponent(input.serviceName)}/scopes/agents/${encodeURIComponent(input.scope.agent_id)}`
  return api(path, {
    method: "PUT",
    body: JSON.stringify(descriptor),
  })
}

/**
 * First-login write path: replaces only the scope's `auth` config member.
 * Unlike `updateServiceScope` (full descriptor overwrite) this never touches
 * the scope's other config keys, its lifecycle, or the service definition.
 */
export async function patchServiceScopeAuth(input: {
  serviceName: string
  scope: ScopeRef
  auth: Record<string, unknown>
}) {
  const query =
    input.scope.type === "store"
      ? "scope=store"
      : `scope=agent&agent_id=${encodeURIComponent(input.scope.agent_id)}`
  return api(
    `/services/${encodeURIComponent(input.serviceName)}/scopes/auth?${query}`,
    {
      method: "PUT",
      body: JSON.stringify({ auth: input.auth }),
    },
  )
}

/**
 * Read-only scope descriptor lookup (`null` when undeclared). Full-descriptor
 * writers that don't own lifecycle — the edit form — echo it back on save so
 * the overwrite cannot drop it.
 */
export async function getServiceScopeDescriptor(input: {
  serviceName: string
  scope: ScopeRef
}): Promise<ScopeDescriptor | null> {
  const query =
    input.scope.type === "store"
      ? "scope=store"
      : `scope=agent&agent_id=${encodeURIComponent(input.scope.agent_id)}`
  const payload = (await api(
    `/services/${encodeURIComponent(input.serviceName)}/scopes/descriptor?${query}`,
  )) as { descriptor?: ScopeDescriptor | null }
  return payload.descriptor ?? null
}

export function parseKvLines(value: string) {
  return value
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean)
    .reduce<Record<string, string>>((acc, line) => {
      const index = line.indexOf("=")
      if (index <= 0) {
        throw new Error(`Invalid key/value line: ${line}`)
      }
      acc[line.slice(0, index).trim()] = line.slice(index + 1).trim()
      return acc
    }, {})
}

export function formatKvLines(value?: Record<string, unknown>) {
  if (!value) return ""
  return Object.entries(value)
    .map(([key, item]) => `${key}=${String(item ?? "")}`)
    .join("\n")
}

function buildServiceConfig(
  input: Pick<
    UpdateServiceScopeInput,
    "transport" | "commandOrUrl" | "description" | "workingDir" | "env" | "headers"
  >,
) {
  const common = {
    transport: input.transport,
    env: input.env || {},
    headers: input.headers || {},
    workingDir: input.workingDir || undefined,
    description: input.description || undefined,
  }
  if (input.transport === "stdio") {
    const command = input.commandOrUrl.split(/\s+/).filter(Boolean)
    return {
      ...common,
      command: command[0],
      args: command.slice(1),
    }
  }

  return {
    ...common,
    url: input.commandOrUrl,
  }
}
