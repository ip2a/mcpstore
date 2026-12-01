import { parse as parseToml, stringify as stringifyToml } from "smol-toml"

import { parseKvLines, type ServiceInstance } from "@/lib/api"
import { getServiceTransport } from "@/lib/service-info"

export type ServiceConfigTransport = "stdio" | "streamable-http"
export type ServiceConfigFormat = "json" | "toml"
export type HandshakeMode = "auto" | "discover" | "initialize"

export const HANDSHAKE_MODES: HandshakeMode[] = ["auto", "discover", "initialize"]

export type ServiceConfigFields = {
  transport: ServiceConfigTransport
  command: string
  argsText: string
  url: string
  description: string
  workingDir: string
  envText: string
  headersText: string
  oauthEnabled: boolean
  /** Which OAuth flow the saved auth config uses (preserved from config). */
  oauthMode: "authorization_code" | "client_credentials"
  oauthClientId: string
  oauthClientMetadataUrl: string
  /** How the OAuth client identity is obtained (authorization_code flow only). */
  oauthRegistration: "dynamic" | "explicit_client_id" | "explicit_metadata"
  /** Preserved advanced authorization_code fields (redirect_uri, scopes, resource, audience, credential_profile, client_auth_method). */
  oauthAdvanced: Record<string, unknown>
  /** Preserved full oauth_client_credentials config; round-tripped untouched. */
  oauthClientCredentials: Record<string, unknown> | null
  handshakeMode: HandshakeMode
}

export const DEFAULT_SERVICE_CONFIG_FIELDS: ServiceConfigFields = {
  transport: "stdio",
  command: "npx",
  argsText: "-y\n@modelcontextprotocol/server-filesystem\n.",
  url: "",
  description: "",
  workingDir: "",
  envText: "",
  headersText: "",
  oauthEnabled: false,
  oauthMode: "authorization_code",
  oauthClientId: "",
  oauthClientMetadataUrl: "",
  oauthRegistration: "dynamic",
  oauthAdvanced: {},
  oauthClientCredentials: null,
  handshakeMode: "initialize",
}

const TRANSPORTS = new Set<ServiceConfigTransport>(["stdio", "streamable-http"])

export function getUiTransportMode(transport: ServiceConfigTransport): "stdio" | "http" {
  return transport === "stdio" ? "stdio" : "http"
}

export function resolveHttpTransport(
  mode: "stdio" | "http",
  _current: ServiceConfigTransport,
): ServiceConfigTransport {
  if (mode === "stdio") return "stdio"
  return "streamable-http"
}

function normalizeTransport(value: unknown): ServiceConfigTransport {
  return typeof value === "string" && TRANSPORTS.has(value as ServiceConfigTransport)
    ? (value as ServiceConfigTransport)
    : "stdio"
}

function formatKvText(value?: Record<string, unknown>) {
  if (!value) return ""
  return Object.entries(value)
    .map(([key, item]) => `${key}=${String(item ?? "")}`)
    .join("\n")
}

function formatArgsText(value: unknown) {
  if (!Array.isArray(value)) return ""
  return value.map((item) => String(item ?? "")).join("\n")
}

function normalizeHandshakeMode(value: unknown): HandshakeMode {
  return typeof value === "string" &&
    (value === "auto" || value === "discover" || value === "initialize")
    ? value
    : "auto"
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

function isDynamicRegistration(value: unknown): boolean {
  return value === "dynamic"
}

export function fieldsToConfig(fields: ServiceConfigFields): Record<string, unknown> {
  const config: Record<string, unknown> = {
    transport: fields.transport,
  }

  if (fields.description.trim()) config.description = fields.description.trim()

  if (fields.transport === "stdio") {
    const env = parseKvLines(fields.envText)
    if (fields.command.trim()) config.command = fields.command.trim()
    const args = fields.argsText
      .split("\n")
      .map((item) => item.trim())
      .filter(Boolean)
    if (args.length) config.args = args
    if (fields.workingDir.trim()) config.workingDir = fields.workingDir.trim()
    if (Object.keys(env).length) config.env = env
  } else {
    const headers = parseKvLines(fields.headersText)
    if (fields.url.trim()) config.url = fields.url.trim()
    if (Object.keys(headers).length) config.headers = headers
    if (fields.oauthEnabled) {
      if (fields.oauthMode === "client_credentials" && fields.oauthClientCredentials) {
        // Client credentials config is preserved verbatim; it is edited in the
        // raw config preview, not in this form.
        config.auth = { ...fields.oauthClientCredentials }
      } else if (fields.oauthMode === "authorization_code") {
        const auth: Record<string, unknown> = {
          type: "oauth_authorization_code",
          ...fields.oauthAdvanced,
        }
        if (fields.oauthRegistration === "dynamic") {
          auth.client_registration = "dynamic"
          delete auth.client_id
          delete auth.client_metadata_url
        } else if (fields.oauthRegistration === "explicit_client_id") {
          const clientId = fields.oauthClientId.trim()
          if (clientId) {
            auth.client_id = clientId
            delete auth.client_metadata_url
          }
        } else {
          const metadataUrl = fields.oauthClientMetadataUrl.trim()
          if (metadataUrl) {
            auth.client_metadata_url = metadataUrl
            delete auth.client_id
          }
        }
        config.auth = auth
      }
    }
  }

  return config
}

export function configToFields(config: Record<string, unknown>): ServiceConfigFields {
  const auth = isRecord(config.auth) ? config.auth : undefined
  const authType = auth?.type
  const oauthEnabled = authType === "oauth_authorization_code" || authType === "oauth_client_credentials"
  const mcpstore =
    config._mcpstore && isRecord(config._mcpstore) ? config._mcpstore : undefined

  const base: ServiceConfigFields = {
    transport: normalizeTransport(config.transport),
    command: String(config.command || ""),
    argsText: formatArgsText(config.args),
    url: String(config.url || ""),
    description: String(config.description || ""),
    workingDir: String(config.workingDir || ""),
    envText: formatKvText(config.env as Record<string, unknown> | undefined),
    headersText: formatKvText(config.headers as Record<string, unknown> | undefined),
    oauthEnabled,
    oauthMode: authType === "oauth_client_credentials" ? "client_credentials" : "authorization_code",
    oauthClientId: "",
    oauthClientMetadataUrl: "",
    oauthRegistration: "dynamic",
    oauthAdvanced: {},
    oauthClientCredentials: null,
    handshakeMode: normalizeHandshakeMode(mcpstore?.handshake_mode),
  }

  if (authType === "oauth_client_credentials") {
    return { ...base, oauthClientCredentials: { ...auth } }
  }
  if (authType === "oauth_authorization_code" && auth) {
    const advanced: Record<string, unknown> = {}
    for (const [key, value] of Object.entries(auth)) {
      if (!["type", "client_id", "client_metadata_url", "client_registration"].includes(key)) {
        advanced[key] = value
      }
    }
    return {
      ...base,
      oauthClientId: String(auth.client_id || ""),
      oauthClientMetadataUrl: String(auth.client_metadata_url || ""),
      oauthRegistration: isDynamicRegistration(auth.client_registration)
        ? "dynamic"
        : auth.client_id
          ? "explicit_client_id"
          : "explicit_metadata",
      oauthAdvanced: advanced,
    }
  }
  return base
}

export type ParsedServiceConfigImport = {
  name?: string
  config: Record<string, unknown>
}

function unwrapMcpServers(parsed: Record<string, unknown>): ParsedServiceConfigImport {
  const mcpServers = parsed.mcpServers
  if (!mcpServers || typeof mcpServers !== "object" || Array.isArray(mcpServers)) {
    return { config: parsed }
  }

  const entries = Object.entries(mcpServers as Record<string, unknown>)
  if (entries.length === 0) {
    throw new Error("mcpServers must contain at least one server")
  }
  if (entries.length > 1) {
    throw new Error("Multiple servers in mcpServers; paste one server at a time")
  }

  const [name, config] = entries[0]
  if (!config || typeof config !== "object" || Array.isArray(config)) {
    throw new Error("Server config must be an object")
  }
  return { name, config: config as Record<string, unknown> }
}

export function parseConfigText(
  format: ServiceConfigFormat,
  text: string,
): Record<string, unknown> {
  return parseImportedServiceConfig(format, text).config
}

export function parseImportedServiceConfig(
  format: ServiceConfigFormat,
  text: string,
): ParsedServiceConfigImport {
  if (!text.trim()) {
    throw new Error(format === "json" ? "JSON config is required" : "TOML config is required")
  }
  if (format === "json") {
    const parsed = JSON.parse(text) as unknown
    if (!parsed || Array.isArray(parsed) || typeof parsed !== "object") {
      throw new Error("JSON config must be an object")
    }
    return unwrapMcpServers(parsed as Record<string, unknown>)
  }
  const parsed = parseToml(text)
  if (!parsed || Array.isArray(parsed) || typeof parsed !== "object") {
    throw new Error("TOML config must be a table/object")
  }
  return unwrapMcpServers(parsed as Record<string, unknown>)
}

export function serializeConfigFields(
  fields: ServiceConfigFields,
  format: ServiceConfigFormat,
): string {
  const config = fieldsToConfig(fields)
  if (format === "json") {
    return `${JSON.stringify(config, null, 2)}\n`
  }
  return `${stringifyToml(config)}\n`
}

export function serviceInstanceToFields(service: ServiceInstance): ServiceConfigFields {
  const transportRaw = getServiceTransport(service)
  const transport: ServiceConfigTransport =
    transportRaw === "streamable-http" ? "streamable-http" : "stdio"

  const fields = configToFields({
    ...(service.effective_config || {}),
    transport,
  })

  if (transport === "stdio") {
    const command = String(service.command || fields.command || "").trim()
    return command ? { ...fields, command } : fields
  }

  const url = String(service.url || fields.url || "").trim()
  return url ? { ...fields, url } : fields
}
