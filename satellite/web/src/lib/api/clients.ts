// Panel-local client discovery and wiring stays on the App face.
import { api, appApi, buildQuery, scopeQuery } from "./client"
export type DetectedBy = "config_file" | "config_dir" | "command"

export type ClientMcpItem = {
  id: string
  name: string
  path: string
  format: "json" | "toml"
  scope: "user" | "project_local" | "project_shared"
  project: string | null
  readers: string[]
  writable: boolean
  /** Content hash of the source file this entry lives in. */
  revision?: string
}

export type ClientEntrySchema = {
  supported_fields: string[]
  /** "string" → command is one string; "array" → [exe, ...args]. */
  command_shape: "string" | "array"
  /** Key holding the env map (e.g. `env` or `environment`). */
  env_key: string
  /** Client type value → the field it requires: `command` or `url`. */
  type_map: Record<string, string>
  /** Fixed members a remote entry carries (e.g. `{ type: "remote", enabled: true }`). */
  gateway_extra: Record<string, unknown>
  /** Key holding the gateway URL in a remote entry; null = no remote support. */
  gateway_url_key: string | null
}

export type ClientInventory = {
  id: string
  label: string
  version?: string | null
  detected_by: DetectedBy | null
  config_path: string
  /** Resolved CLI binary on PATH when available; null if not found. */
  executable_path?: string | null
  config_exists: boolean
  mcp_servers: string[] | null
  items: ClientMcpItem[]
  diagnostics: string[]
  unsupported_fields: string[]
  /** Entry-shape rules from the plugin manifest; null when detect-only. */
  entry_schema: ClientEntrySchema | null
  wired: boolean
  wired_url: string | null
}

export type GatewayBootPhase = "spawning" | "mounting" | "binding" | "ready" | "failed"

export type GatewayBoot = {
  phase: GatewayBootPhase
  done?: number
  total?: number
  message?: string
  error?: string
}

export type GatewayStatus = {
  running: boolean
  starting?: boolean
  pid: number | null
  host: string
  port: number
  path: string
  url: string
  summary: unknown
  boot?: GatewayBoot | null
  /** The generic mount's scope as currently served (`store` | `agent:<id>`). */
  scope?: string
  /** Dedicated agent mounts the running launch serves (`/mcp/<id>` each). */
  agent_scopes?: string[]
}

export type GatewayRequestRecord = {
  seq: number
  call_id: string
  phase: "routing" | "calling_upstream" | "succeeded" | "failed"
  upstream_name: string | null
  namespace_applied: boolean
  name_mapped: boolean
  error: string | null
  routing_ms: number | null
  request_write_ms?: number | null
  first_byte_ms?: number | null
  response_read_ms?: number | null
  at_unix_ms: number
  caller: string | null
  kind: "tool" | "prompt" | "resource"
  name: string
  instance_id: string | null
  service_name: string
  duration_ms: number
  success: boolean
}

export type GatewayRequestsPage = {
  running: boolean
  requests: GatewayRequestRecord[]
  latest_seq: number
}

export type ScopeRef = { type: "store" } | { type: "agent"; agent_id: string }

export type ExposeConfig = {
  session_state: boolean
  tool: boolean
  prompt: boolean
  resource: boolean
  openapi: boolean
  service: boolean
  kv: boolean
  search: boolean
}

export type WiredEntry = {
  client_id: string
  url: string
  applied_at_unix_ms: number
  // Effective values injected by the backend (default config derives to Agent{agent_id:client_id} + all false).
  scope: ScopeRef
  expose: ExposeConfig
}

export type ClientDocument = {
  has_documents: boolean
  path: string | null
  format: "json" | "toml" | null
  servers_key: string | null
  entries: Record<string, unknown>
  items: (ClientMcpItem & { value: unknown })[]
  /** Declared write targets, one per document locator. */
  sections: ClientDocumentSection[]
  diagnostics: string[]
  revision: string
  url: string
  recommended: Record<string, unknown> | null
}

/** One declared MCP document the panel may add into. */
export type ClientDocumentSection = {
  scope: "user" | "project_shared"
  project: string | null
  path: string
  format: "json" | "toml"
  revision: string
  writable: boolean
  create_file: boolean
  create_container: boolean
}

export type ClientDocumentChange = {
  name: string
  revision: string
  entry_id?: string
  /** Bare add target section; absent → the primary document. */
  scope?: "user" | "project_shared"
} & ({ action: "add" | "edit"; value: Record<string, unknown> } | { action: "delete" })

export function listClients(workspace?: string): Promise<ClientInventory[]> {
  return appApi<{ clients: ClientInventory[] }>(`/clients${buildQuery({ workspace })}`).then(
    (payload) => payload.clients,
  )
}

export function getClientVersion(clientId: string): Promise<string | null> {
  return appApi<{ version: string | null }>(`/clients/${clientId}/version`).then(
    (payload) => payload.version,
  )
}

export function getClientDocument(client: string, workspace?: string): Promise<ClientDocument> {
  return appApi(`/clients/${encodeURIComponent(client)}/document${buildQuery({ workspace })}`, {
    cache: "no-store",
  })
}

export function saveClientDocument(
  client: string,
  change: ClientDocumentChange,
  workspace?: string,
): Promise<ClientDocument> {
  return appApi(`/clients/${encodeURIComponent(client)}/document${buildQuery({ workspace })}`, {
    method: "POST",
    body: JSON.stringify(change),
  })
}

export function wireClient(client: string): Promise<WiredEntry> {
  return appApi(`/gateway/wire${buildQuery({ client })}`, { method: "POST" })
}

export function unwireClient(client: string): Promise<WiredEntry> {
  return appApi(`/gateway/unwire${buildQuery({ client })}`, { method: "POST" })
}

export function getGatewayStatus(): Promise<GatewayStatus> {
  return api("/gateway/status")
}

/**
 * Resolve into a ready gateway serving `scope` before answering: start one
 * when none runs, hot-add the scope's mount when a running gateway lacks it.
 */
export function ensureGateway(scope: ScopeRef): Promise<GatewayStatus> {
  return appApi<GatewayStatus>(`/gateway/ensure${scopeQuery(scope)}`, { method: "POST" })
}

/** wait_ms enables long polling (backend cap 25s). */
export function getGatewayRequests(after: number, waitMs?: number): Promise<GatewayRequestsPage> {
  return api(`/gateway/requests${buildQuery({ after, wait_ms: waitMs })}`)
}

/**
 * Per-mount projection issues from the gateway child (externally tagged
 * Rust enum serialized as {"Down": {...}}, {"SkippedTool": {...}}, ...).
 */
export type GatewayProjectionIssue =
  | { Down: { service: string; reason: string } }
  | { SkippedTool: { service: string | null; tool: string | null; reason: string } }
  | { DegradedTool: { service: string; tool: string } }

export type GatewayProjectionMount = {
  /** Caller mount label (/mcp/<id> segment); null on the generic mount. */
  caller: string | null
  issues: GatewayProjectionIssue[]
}

export type GatewayProjection = {
  running: boolean
  mounts: GatewayProjectionMount[]
}

export function getGatewayProjection(): Promise<GatewayProjection> {
  return api("/gateway/projection")
}

export function getWiredClients(): Promise<WiredEntry[]> {
  return appApi<WiredEntry[]>("/gateway/wired")
}
