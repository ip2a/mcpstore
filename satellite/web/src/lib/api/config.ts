// Service configuration belongs to the selected daemon resource.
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
import type { ExposeConfig, GatewayBoot } from "./clients"

export type McpHubOptions = {
  scope?: "store" | "agent"
  agentId?: string
  /** Extra dedicated agent mounts (`/mcp/<id>`), comma-joined into the query. */
  agentScopes?: string[]
  transport: "stdio" | "streamable-http"
  host?: string
  port?: number
  path?: string
  instanceId?: string
  sessionKey?: string
  /**
   * Legacy hub query flags. UI no longer sets these — management tools belong to a
   * future standalone mcpstore management MCP (not the gateway). Kept for API compat.
   */
  expose?: Partial<ExposeConfig>
}

export type McpHubStatus = {
  running: boolean
  starting?: boolean
  boot?: GatewayBoot | null
  pid: number | null
  background_supported: boolean
  transport: string
  host: string
  port: number
  path: string
  url: string | null
  command: string | null
  args: string[]
}

function mcpHubQuery(options: McpHubOptions) {
  const expose = options.expose
  return buildQuery({
    scope: options.scope,
    agent_id: options.agentId,
    agent_scopes: options.agentScopes?.length ? options.agentScopes.join(",") : undefined,
    transport: options.transport,
    host: options.host,
    port: options.port,
    path: options.path,
    instance_id: options.instanceId,
    session_key: options.sessionKey,
    expose_session_state: expose?.session_state,
    expose_tool: expose?.tool,
    expose_prompt: expose?.prompt,
    expose_resource: expose?.resource,
    expose_openapi: expose?.openapi,
    expose_service: expose?.service,
    expose_kv: expose?.kv,
    expose_search: expose?.search,
  })
}

export async function getMcpHubDescriptor(options: McpHubOptions) {
  return api<{
    transport: string
    command: string | null
    args: string[]
    url: string | null
  }>(`/gateway/descriptor${mcpHubQuery(options)}`)
}

export async function getMcpHubStatus(options: McpHubOptions) {
  return api<McpHubStatus>(`/gateway/status${mcpHubQuery(options)}`)
}

export async function startMcpHub(options: McpHubOptions) {
  return api<{
    running: boolean
    starting?: boolean
    pid: number | null
    url: string | null
    boot?: GatewayBoot | null
  }>(`/gateway/start${mcpHubQuery(options)}`, { method: "POST" })
}

export async function stopMcpHub() {
  return api<{ running: boolean; pid?: number | null }>("/gateway/stop", {
    method: "POST",
  })
}

export async function importClientServices(client: string, path: string, names: string[]) {
  return api<{ imported: Array<{ name: string; transport: string }> }>("/client-config/import", {
    method: "POST",
    body: JSON.stringify({ client, path, names }),
  })
}
