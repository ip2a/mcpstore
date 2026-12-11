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
  protocolVersion?: string
}) {
  const base = { ...input.config }
  const descriptor: ScopeDescriptor = {}
  if ("auth" in base || "auth_method" in base) {
    // Older definitions may already own a shared grant. Preserve that base
    // exactly; the form describes authentication for the selected scope.
    const native = await api<{ mcpServers: Record<string, Record<string, unknown>> }>(
      "/config?format=native",
    )
    if (Object.prototype.hasOwnProperty.call(native.mcpServers, input.name)) {
      const definition = native.mcpServers[input.name]
      const scopeConfig: Record<string, unknown> = {}
      for (const key of ["auth", "auth_method"]) {
        if (key in base) scopeConfig[key] = base[key]
        if (key in definition) base[key] = definition[key]
        else delete base[key]
      }
      descriptor.config = scopeConfig
    }
  }
  const scopes =
    input.scope.type === "store"
      ? { store: descriptor }
      : { agents: { [input.scope.agent_id]: descriptor } }
  const existing =
    input.config._mcpstore && typeof input.config._mcpstore === "object"
      ? (input.config._mcpstore as Record<string, unknown>)
      : {}
  const payload = {
    ...base,
    _mcpstore: {
      ...existing,
      scopes,
      ...(input.lifecycle ? { lifecycle: input.lifecycle } : {}),
      ...(input.handshakeMode && input.handshakeMode !== "auto"
        ? { handshake_mode: input.handshakeMode }
        : {}),
      ...(input.protocolVersion && input.protocolVersion !== "auto"
        ? { protocol_version: input.protocolVersion }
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
    ...(input.protocolVersion && input.protocolVersion !== "auto"
      ? { protocol_version: input.protocolVersion }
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
 * First-login write path: replaces only the scope's `auth` config member and
 * `auth_method` intent. Unlike `updateServiceScope` (full descriptor
 * overwrite) this never touches the scope's other config keys, its lifecycle,
 * or the service definition. `auth: null` removes a stale grant (switching to
 * a header-based or no-auth method).
 */
export async function patchServiceScopeAuth(input: {
  serviceName: string
  scope: ScopeRef
  auth: Record<string, unknown> | null
  authMethod?: string
}) {
  const query =
    input.scope.type === "store"
      ? "scope=store"
      : `scope=agent&agent_id=${encodeURIComponent(input.scope.agent_id)}`
  return api(`/services/${encodeURIComponent(input.serviceName)}/scopes/auth?${query}`, {
    method: "PUT",
    body: JSON.stringify({
      auth: input.auth,
      ...(input.authMethod ? { auth_method: input.authMethod } : {}),
    }),
  })
}

/** Saves the OAuth client secret for a pre-registered client into the system
 * keyring (never into the service config). Requires the scope instance. */
export async function saveServiceClientSecret(input: {
  serviceName: string
  scope: ScopeRef
  clientSecret: string
}) {
  const query =
    input.scope.type === "store"
      ? "scope=store"
      : `scope=agent&agent_id=${encodeURIComponent(input.scope.agent_id)}`
  return api(`/services/${encodeURIComponent(input.serviceName)}/auth/client-secret?${query}`, {
    method: "POST",
    body: JSON.stringify({ client_secret: input.clientSecret }),
  })
}

/** Removes a previously saved OAuth client secret from the system keyring. */
export async function clearServiceClientSecret(input: { serviceName: string; scope: ScopeRef }) {
  const query =
    input.scope.type === "store"
      ? "scope=store"
      : `scope=agent&agent_id=${encodeURIComponent(input.scope.agent_id)}`
  return api(`/services/${encodeURIComponent(input.serviceName)}/auth/client-secret?${query}`, {
    method: "DELETE",
  })
}

/** Saves a PEM private key into the system keyring: the `private_key_jwt`
 * client key or the jwt-bearer signing key. */
export async function saveServicePrivateKey(input: {
  serviceName: string
  scope: ScopeRef
  privateKeyPem: string
}) {
  const query =
    input.scope.type === "store"
      ? "scope=store"
      : `scope=agent&agent_id=${encodeURIComponent(input.scope.agent_id)}`
  return api(`/services/${encodeURIComponent(input.serviceName)}/auth/private-key?${query}`, {
    method: "POST",
    body: JSON.stringify({ private_key_pem: input.privateKeyPem }),
  })
}

/** Removes a previously saved private key from the system keyring. */
export async function clearServicePrivateKey(input: { serviceName: string; scope: ScopeRef }) {
  const query =
    input.scope.type === "store"
      ? "scope=store"
      : `scope=agent&agent_id=${encodeURIComponent(input.scope.agent_id)}`
  return api(`/services/${encodeURIComponent(input.serviceName)}/auth/private-key?${query}`, {
    method: "DELETE",
  })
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
