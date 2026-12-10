import { parse as parseToml, stringify as stringifyToml } from "smol-toml"

import { parseKvLines, type AuthStatusView, type ServiceInstance } from "@/lib/api"
import { getServiceTransport } from "@/lib/service-info"

export type ServiceConfigTransport = "stdio" | "streamable-http"
export type ServiceConfigFormat = "json" | "toml"
export type HandshakeMode = "auto" | "discover" | "initialize"

export const HANDSHAKE_MODES: HandshakeMode[] = ["auto", "discover", "initialize"]

/** Authentication method intent (mirrors the backend `AuthMethod` enum).
 * `auto` stays `auto` after a login materializes an OAuth grant — the grant
 * is the resolved artifact, not a rewrite of the method. */
export type AuthMethodSelection =
  | "auto"
  | "none"
  | "bearer"
  | "oauth"
  | "client_credentials"
  | "jwt_bearer"

/** MCP protocol versions the daemon can pin for the client handshake; `auto`
 * lets rmcp negotiate its latest supported version. */
export const PROTOCOL_VERSIONS = [
  "2026-07-28",
  "2025-11-25",
  "2025-06-18",
  "2025-03-26",
  "2024-11-05",
] as const

function normalizeProtocolVersion(value: unknown): string {
  return typeof value === "string" && (PROTOCOL_VERSIONS as readonly string[]).includes(value)
    ? value
    : "auto"
}

/** Registration strategy for the interactive OAuth flow (mirrors the backend
 * `ClientRegistrationMode` plus the identity it pairs with). */
export type OAuthRegistrationStrategy = "auto" | "prereg" | "cimd" | "dcr"

export type OAuthClientAuthMethod =
  | "none"
  | "client_secret_basic"
  | "client_secret_post"
  | "private_key_jwt"

/** Methods of the interactive and jwt-bearer grants: a secret, or none. */
export const OAUTH_CLIENT_AUTH_METHODS: OAuthClientAuthMethod[] = [
  "none",
  "client_secret_basic",
  "client_secret_post",
]

/** Methods of the client-credentials grant: a secret, or a signing key. */
export const MACHINE_CLIENT_AUTH_METHODS: OAuthClientAuthMethod[] = [
  "client_secret_post",
  "private_key_jwt",
]

const AUTH_METHODS: Set<string> = new Set([
  "auto",
  "none",
  "bearer",
  "oauth",
  "client_credentials",
  "jwt_bearer",
])

export type ServiceConfigFields = {
  transport: ServiceConfigTransport
  command: string
  argsText: string
  url: string
  description: string
  workingDir: string
  envText: string
  headersText: string
  authMethod: AuthMethodSelection
  /** Bearer token for the bearer method (the `Authorization` header value is
   * carved out of `headersText` while the bearer method is selected). */
  bearerToken: string
  oauthStrategy: OAuthRegistrationStrategy
  oauthClientId: string
  oauthClientMetadataUrl: string
  oauthClientAuthMethod: OAuthClientAuthMethod
  /** Space-separated scope override; empty = server-declared scopes. */
  oauthScopes: string
  /** Transient keyring values — saved through the auth API after the
   * service config exists, never serialized into the config. The stored
   * value is never read back, so `oauthClear*` queues its removal instead. */
  oauthClientSecret: string
  oauthClearClientSecret: boolean
  oauthPrivateKey: string
  oauthClearPrivateKey: boolean
  /** Preserved advanced authorization_code fields (redirect_uri, resource, audience, credential_profile). */
  oauthAdvanced: Record<string, unknown>
  /** OAuth grant materialized by an earlier login while the method stayed
   * Auto; preserved verbatim so token reuse keeps working. */
  resolvedGrant: Record<string, unknown> | null
  /** Preserved full oauth_client_credentials config; client_id and scopes are
   * editable, every other member round-trips untouched. */
  oauthClientCredentials: Record<string, unknown> | null
  /** Preserved full oauth_jwt_bearer config; identity fields are editable,
   * every other member round-trips untouched. */
  oauthJwtBearer: Record<string, unknown> | null
  /** XAA subject: the ID-JAG `sub` claim (the user the assertion represents). */
  oauthSubject: string
  /** XAA token endpoint of the resource authorization server. */
  oauthTokenEndpoint: string
  handshakeMode: HandshakeMode
  /** Pinned MCP protocol version; `auto` = rmcp negotiates its latest. */
  protocolVersion: string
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
  authMethod: "auto",
  bearerToken: "",
  oauthStrategy: "auto",
  oauthClientId: "",
  oauthClientMetadataUrl: "",
  oauthClientAuthMethod: "none",
  oauthScopes: "",
  oauthClientSecret: "",
  oauthClearClientSecret: false,
  oauthPrivateKey: "",
  oauthClearPrivateKey: false,
  oauthAdvanced: {},
  resolvedGrant: null,
  oauthClientCredentials: null,
  oauthJwtBearer: null,
  oauthSubject: "",
  oauthTokenEndpoint: "",
  handshakeMode: "initialize",
  protocolVersion: "auto",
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

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
}

function headerRecord(value: unknown): Record<string, string> {
  if (!isRecord(value)) return {}
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, String(item ?? "")]))
}

/** Case-insensitive lookup of a header name in a header record. */
export function findHeader(headers: Record<string, string>, name: string): string | null {
  const lower = name.toLowerCase()
  for (const key of Object.keys(headers)) {
    if (key.trim().toLowerCase() === lower) return key
  }
  return null
}

function stripBearerPrefix(value: string): string {
  return value.trim().replace(/^Bearer\s+/i, "")
}

function parseScopeList(text: string): string[] {
  return text.trim().split(/\s+/).filter(Boolean)
}

const HTTP_TYPE_ALIASES = new Set([
  "http",
  "https",
  "sse",
  "streamable-http",
  "streamable_http",
  "streamablehttp",
  "remote",
  "url",
])
const STDIO_TYPE_ALIASES = new Set(["stdio", "local", "command"])

/** Quote-aware tokenizer so one-line commands like `npx -y pkg` or
 * `python "C:\path with space\x.py"` split without eating spaces. */
function tokenizeCommandLine(value: string): string[] {
  const tokens: string[] = []
  for (const match of value.matchAll(/"([^"]*)"|'([^']*)'|(\S+)/g)) {
    tokens.push(match[1] ?? match[2] ?? match[3] ?? "")
  }
  return tokens
}

function normalizeEntryArgs(value: unknown): string[] {
  if (Array.isArray(value)) {
    return value.map((item) => String(item ?? "")).filter((item) => item.length > 0)
  }
  if (typeof value === "string" && value.trim()) return tokenizeCommandLine(value)
  return []
}

/** Best-effort normalization of a single MCP server entry from common client
 * formats (`.mcp.json` / Claude Desktop / Cursor / Smithery / OpenCode /
 * Copilot CLI) into the daemon's ServerConfig schema:
 *  - `type`/`transport` aliases (stdio|local|http|sse|remote|…) map to
 *    stdio | streamable-http; missing but `command`/`url` present → inferred;
 *  - `environment` → `env`, `cwd`/`working_directory` → `workingDir`;
 *  - string `args` or a one-line `command` split into command + args;
 *  - a bare Bearer `Authorization` header with no auth config becomes
 *    `auth_method: "bearer"` so the token lands in the dedicated field.
 * Unknown members stay in place; they round-trip through the backend's
 * extra map and are simply not rendered by the form. */
export function normalizeMcpServerEntry(value: unknown): Record<string, unknown> {
  if (!isRecord(value)) throw new Error("Server config must be an object")
  const next: Record<string, unknown> = { ...value }

  const rawType = typeof next.type === "string" ? next.type.trim().toLowerCase() : ""
  const rawTransport = typeof next.transport === "string" ? next.transport.trim().toLowerCase() : ""
  const kind =
    HTTP_TYPE_ALIASES.has(rawType) || HTTP_TYPE_ALIASES.has(rawTransport)
      ? "http"
      : STDIO_TYPE_ALIASES.has(rawType) || STDIO_TYPE_ALIASES.has(rawTransport)
        ? "stdio"
        : null

  if (!next.env && isRecord(next.environment)) next.env = next.environment
  if (!next.workingDir) {
    if (typeof next.cwd === "string") next.workingDir = next.cwd
    else if (typeof next.working_directory === "string") next.workingDir = next.working_directory
  }

  const args = normalizeEntryArgs(next.args)
  const commandText = typeof next.command === "string" ? next.command.trim() : ""
  const urlText = typeof next.url === "string" ? next.url.trim() : ""
  const resolved = kind ?? (commandText ? "stdio" : urlText ? "http" : null)
  if (!resolved) throw new Error("Server entry needs a command or a url")

  if (resolved === "stdio") {
    next.transport = "stdio"
    if (!commandText) throw new Error("stdio entry requires command")
    next.command = commandText
    const line = tokenizeCommandLine(commandText)
    if (line.length > 1 && !/^[A-Za-z]:[\\/]/.test(line[0])) {
      // One-line command pasted from a README: head is the command, tail joins
      // args. A head starting with a drive letter is a Windows path that lost
      // its quotes (`C:\Program Files\nodejs\npx.cmd`), not a command line.
      next.command = line[0]
      next.args = [...line.slice(1), ...args]
    } else if (args.length) {
      next.args = args
    }
  } else {
    next.transport = "streamable-http"
    if (!urlText) throw new Error("http entry requires url")
    next.url = urlText

    const hasAuthConfig =
      (isRecord(next.auth) && Object.keys(next.auth).length > 0) ||
      (typeof next.auth_method === "string" &&
        next.auth_method.trim() &&
        next.auth_method.trim().toLowerCase() !== "auto")
    if (!hasAuthConfig && isRecord(next.headers)) {
      const authorizationKey = findHeader(headerRecord(next.headers), "authorization")
      const authorization = authorizationKey
        ? String(next.headers[authorizationKey] ?? "").trim()
        : ""
      if (/^bearer\s+/i.test(authorization)) next.auth_method = "bearer"
    }
  }

  delete next.type
  delete next.enabled
  if (next.env !== undefined) delete next.environment
  if (next.workingDir !== undefined) {
    delete next.cwd
    delete next.working_directory
  }
  return next
}

function normalizeAuthMethod(value: unknown, authType: unknown): AuthMethodSelection {
  if (typeof value === "string" && AUTH_METHODS.has(value)) {
    return value as AuthMethodSelection
  }
  if (authType === "oauth_client_credentials") return "client_credentials"
  if (authType === "oauth_jwt_bearer") return "jwt_bearer"
  if (authType === "oauth_authorization_code") return "oauth"
  return "auto"
}

function normalizeClientAuthMethod(value: unknown): OAuthClientAuthMethod {
  return value === "client_secret_basic" || value === "client_secret_post" ? value : "none"
}

/** `client_auth_method` of a secret-or-none grant (interactive, jwt-bearer);
 * `undefined` at the backend default, which is omitted from the config. */
function secretAuthMethod(method: OAuthClientAuthMethod): string | undefined {
  return method === "client_secret_basic" || method === "client_secret_post" ? method : undefined
}

function fieldsHaveGrantIdentity(fields: ServiceConfigFields): boolean {
  return (
    fields.oauthStrategy === "dcr" ||
    fields.oauthStrategy === "prereg" ||
    fields.oauthStrategy === "cimd" ||
    Boolean(fields.oauthClientId.trim()) ||
    Boolean(fields.oauthClientMetadataUrl.trim())
  )
}

/** Build the authorization-code grant from the form fields. Advanced members
 * (redirect_uri, resource, audience, credential_profile) are preserved from
 * `oauthAdvanced`; identity, scopes, and client auth method come from the
 * dedicated fields. */
function buildAuthorizationCodeAuth(fields: ServiceConfigFields): Record<string, unknown> {
  const auth: Record<string, unknown> = {
    type: "oauth_authorization_code",
    ...fields.oauthAdvanced,
  }
  delete auth.client_id
  delete auth.client_metadata_url
  delete auth.client_registration
  delete auth.client_auth_method
  delete auth.scopes

  const scopes = parseScopeList(fields.oauthScopes)
  if (scopes.length) auth.scopes = scopes
  const authMethod = secretAuthMethod(fields.oauthClientAuthMethod)
  if (authMethod) auth.client_auth_method = authMethod

  const clientId = fields.oauthClientId.trim()
  const metadataUrl = fields.oauthClientMetadataUrl.trim()
  if (fields.oauthStrategy === "dcr") {
    auth.client_registration = "dynamic"
  } else if (fields.oauthStrategy === "prereg" || clientId) {
    auth.client_registration = "explicit"
    if (clientId) auth.client_id = clientId
  } else if (fields.oauthStrategy === "cimd" || metadataUrl) {
    auth.client_registration = "explicit"
    if (metadataUrl) auth.client_metadata_url = metadataUrl
  }
  return auth
}

/** Build the machine-grant from the preserved client-credentials config plus
 * the editable client_id, scopes, and client authentication. */
function buildClientCredentialsAuth(fields: ServiceConfigFields): Record<string, unknown> {
  const auth: Record<string, unknown> = {
    ...(fields.oauthClientCredentials ?? {}),
    type: "oauth_client_credentials",
    client_auth_method:
      fields.oauthClientAuthMethod === "private_key_jwt" ? "private_key_jwt" : "client_secret_post",
  }
  const clientId = fields.oauthClientId.trim()
  if (clientId) auth.client_id = clientId
  const scopes = parseScopeList(fields.oauthScopes)
  if (scopes.length) auth.scopes = scopes
  return auth
}

/** Build the XAA grant from the preserved jwt-bearer config plus the editable
 * identity fields (client_id, subject, token endpoint, scopes) and the
 * optional client authentication. */
function buildJwtBearerAuth(fields: ServiceConfigFields): Record<string, unknown> {
  const auth: Record<string, unknown> = {
    ...(fields.oauthJwtBearer ?? {}),
    type: "oauth_jwt_bearer",
  }
  delete auth.client_auth_method
  const authMethod = secretAuthMethod(fields.oauthClientAuthMethod)
  if (authMethod) auth.client_auth_method = authMethod
  const clientId = fields.oauthClientId.trim()
  if (clientId) auth.client_id = clientId
  const subject = fields.oauthSubject.trim()
  if (subject) auth.subject = subject
  const tokenEndpoint = fields.oauthTokenEndpoint.trim()
  if (tokenEndpoint) auth.token_endpoint = tokenEndpoint
  const scopes = parseScopeList(fields.oauthScopes)
  if (scopes.length) auth.scopes = scopes
  return auth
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

    if (fields.authMethod === "bearer") {
      // The bearer token owns the Authorization header while selected:
      // empty token removes it, a value (re)writes it.
      const authorizationKey = findHeader(headers, "authorization")
      if (authorizationKey) delete headers[authorizationKey]
      const token = fields.bearerToken.trim()
      if (token) headers.Authorization = `Bearer ${token}`
    }
    if (Object.keys(headers).length) config.headers = headers

    // Auto never materializes a grant by itself: anonymous-first connect, and
    // the login click (auth panel) writes the grant it resolved. An already
    // materialized grant is rebuilt from the fields so edits round-trip.
    if (
      fields.authMethod === "oauth" ||
      fields.authMethod === "client_credentials" ||
      fields.authMethod === "jwt_bearer" ||
      (fields.authMethod === "auto" && fieldsHaveGrantIdentity(fields))
    ) {
      config.auth =
        fields.authMethod === "client_credentials"
          ? buildClientCredentialsAuth(fields)
          : fields.authMethod === "jwt_bearer"
            ? buildJwtBearerAuth(fields)
            : buildAuthorizationCodeAuth(fields)
    } else if (fields.authMethod === "auto" && fields.resolvedGrant) {
      config.auth = { ...fields.resolvedGrant }
    }
    if (fields.authMethod !== "auto") config.auth_method = fields.authMethod
  }

  return config
}

const AUTH_CODE_PRESERVED_KEYS = new Set([
  "type",
  "client_id",
  "client_metadata_url",
  "client_registration",
  "scopes",
  "client_auth_method",
])

export function configToFields(config: Record<string, unknown>): ServiceConfigFields {
  const auth = isRecord(config.auth) ? config.auth : undefined
  const authType = auth?.type
  const authMethod = normalizeAuthMethod(config.auth_method, authType)
  const headers = headerRecord(config.headers)
  const mcpstore = config._mcpstore && isRecord(config._mcpstore) ? config._mcpstore : undefined

  // The bearer method owns the Authorization header: carve it out of the
  // generic headers editor so the dedicated token field is the single source.
  let headersText = formatKvText(headers)
  let bearerToken = ""
  if (authMethod === "bearer") {
    const remaining = { ...headers }
    const authorizationKey = findHeader(remaining, "authorization")
    if (authorizationKey) {
      bearerToken = stripBearerPrefix(remaining[authorizationKey])
      delete remaining[authorizationKey]
      headersText = formatKvText(remaining)
    }
  }

  const base: ServiceConfigFields = {
    transport: normalizeTransport(config.transport),
    command: String(config.command || ""),
    argsText: formatArgsText(config.args),
    url: String(config.url || ""),
    description: String(config.description || ""),
    workingDir: String(config.workingDir || ""),
    envText: formatKvText(config.env as Record<string, unknown> | undefined),
    headersText,
    authMethod,
    bearerToken,
    oauthStrategy: "auto",
    oauthClientId: "",
    oauthClientMetadataUrl: "",
    oauthClientAuthMethod: "none",
    oauthScopes: "",
    oauthClientSecret: "",
    oauthClearClientSecret: false,
    oauthPrivateKey: "",
    oauthClearPrivateKey: false,
    oauthAdvanced: {},
    resolvedGrant: null,
    oauthClientCredentials: null,
    oauthJwtBearer: null,
    oauthSubject: "",
    oauthTokenEndpoint: "",
    handshakeMode: normalizeHandshakeMode(mcpstore?.handshake_mode),
    protocolVersion: normalizeProtocolVersion(mcpstore?.protocol_version),
  }

  if (authType === "oauth_client_credentials" && auth) {
    const scopes = Array.isArray(auth.scopes) ? auth.scopes.map(String) : []
    return {
      ...base,
      oauthClientId: String(auth.client_id || ""),
      oauthScopes: scopes.join(" "),
      oauthClientAuthMethod:
        auth.client_auth_method === "private_key_jwt" ? "private_key_jwt" : "client_secret_post",
      oauthClientCredentials: { ...auth },
    }
  }
  if (authType === "oauth_jwt_bearer" && auth) {
    const scopes = Array.isArray(auth.scopes) ? auth.scopes.map(String) : []
    return {
      ...base,
      oauthClientId: String(auth.client_id || ""),
      oauthSubject: String(auth.subject || ""),
      oauthTokenEndpoint: String(auth.token_endpoint || ""),
      oauthScopes: scopes.join(" "),
      oauthClientAuthMethod: normalizeClientAuthMethod(auth.client_auth_method),
      oauthJwtBearer: { ...auth },
    }
  }
  if (authType === "oauth_authorization_code" && auth) {
    const advanced: Record<string, unknown> = {}
    for (const [key, value] of Object.entries(auth)) {
      if (!AUTH_CODE_PRESERVED_KEYS.has(key)) advanced[key] = value
    }
    const scopes = Array.isArray(auth.scopes) ? auth.scopes.map(String) : []
    const registration = auth.client_registration
    return {
      ...base,
      oauthClientId: String(auth.client_id || ""),
      oauthClientMetadataUrl: String(auth.client_metadata_url || ""),
      oauthClientAuthMethod: normalizeClientAuthMethod(auth.client_auth_method),
      oauthScopes: scopes.join(" "),
      oauthStrategy:
        registration === "dynamic"
          ? "dcr"
          : auth.client_id
            ? "prereg"
            : auth.client_metadata_url
              ? "cimd"
              : "auto",
      oauthAdvanced: advanced,
      // A grant under the Auto method was materialized by a login; preserved
      // verbatim so a no-op save keeps token reuse intact.
      resolvedGrant: authMethod === "auto" ? { ...auth } : null,
    }
  }
  return base
}

export type ParsedServiceConfigImport = {
  name?: string
  config: Record<string, unknown>
}

function unwrapMcpServers(parsed: Record<string, unknown>): ParsedServiceConfigImport {
  // `mcpServers` = Claude/Cursor/VS Code style; `mcp` = OpenCode style.
  const wrapper = isRecord(parsed.mcpServers)
    ? parsed.mcpServers
    : isRecord(parsed.mcp)
      ? parsed.mcp
      : null

  if (!wrapper) {
    // No wrapper: treat the document itself as one server entry (a bare
    // `{ "url": …, "type": "http" }` paste). If it does not look like a
    // server entry at all, keep it verbatim for the form to sort out.
    try {
      return { config: normalizeMcpServerEntry(parsed) }
    } catch {
      return { config: parsed }
    }
  }

  const entries = Object.entries(wrapper)
  if (entries.length === 0) {
    throw new Error("mcpServers must contain at least one server")
  }
  if (entries.length > 1) {
    throw new Error("Multiple servers in mcpServers; paste one server at a time")
  }

  const [name, config] = entries[0]
  return { name, config: normalizeMcpServerEntry(config) }
}

/** JSON with comments / trailing commas, a bare `"mcpServers": {…}` fragment,
 * or quoted-key JSON — anything an MCP client's README might tell you to
 * paste. Extracted from the surrounding text before JSON.parse. */
function lenientJsonParse(text: string): Record<string, unknown> {
  let body = text.trim()

  const fragment = body.match(/"mcpServers"\s*:\s*(\{[\s\S]*\})/)
  if (!body.startsWith("{") && fragment) {
    body = `{${fragment[0]}}`
  }

  const stripped = body
    .replace(/"(?:[^"\\]|\\.)*"|\/\*[\s\S]*?\*\/|\/\/[^\n]*/g, (match) =>
      match.startsWith('"') ? match : " ",
    )
    .replace(/,(\s*[}\]])/g, "$1")

  const parsed: unknown = JSON.parse(stripped)
  if (!parsed || Array.isArray(parsed) || typeof parsed !== "object") {
    throw new Error("JSON config must be an object")
  }
  return parsed as Record<string, unknown>
}

function parseTextAsRecord(format: ServiceConfigFormat, text: string): Record<string, unknown> {
  if (format === "json") {
    const parsed: unknown = JSON.parse(text)
    if (!parsed || Array.isArray(parsed) || typeof parsed !== "object") {
      throw new Error("JSON config must be an object")
    }
    return parsed as Record<string, unknown>
  }
  const parsed = parseToml(text)
  if (!parsed || Array.isArray(parsed) || typeof parsed !== "object") {
    throw new Error("TOML config must be a table/object")
  }
  return parsed as Record<string, unknown>
}

/** Sniff the format of a pasted snippet: JSON wins on the first meaningful
 * character; TOML wins on a `key = value` line. Falls back to the requested
 * format when neither matches. */
function detectFormat(text: string, fallback: ServiceConfigFormat): ServiceConfigFormat {
  const trimmed = text.trim()
  if (!trimmed) return fallback
  if (trimmed.startsWith("{") || trimmed.startsWith("[")) return "json"
  if (/^[A-Za-z_][\w.-]*\s*=\s*/m.test(trimmed)) return "toml"
  return fallback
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
  let parsed: Record<string, unknown>
  try {
    parsed = format === "json" ? lenientJsonParse(text) : parseTextAsRecord(format, text)
  } catch (first) {
    // Wrong-format paste (JSON into the TOML tab or vice versa): retry in the
    // sniffed format so switching tabs manually is never required.
    const detected = detectFormat(text, format)
    if (detected === format) throw first
    parsed = parseTextAsRecord(detected, text)
  }
  return unwrapMcpServers(parsed)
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

export function serviceInstanceToFields(
  service: Pick<ServiceInstance, "effective_config" | "transport" | "command" | "url">,
): ServiceConfigFields {
  const transportRaw = getServiceTransport(service)
  // The backend reports "http" (ServerConfig.transport); the historical UI
  // name for the same transport is "streamable-http". Anything else is stdio.
  const transport: ServiceConfigTransport =
    transportRaw === "streamable-http" || transportRaw === "http" ? "streamable-http" : "stdio"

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

export type AuthPlanEntry = {
  kind: "blocker" | "warning" | "step"
  /** i18n key for the entry text. */
  key: string
  /** Substitution values for the i18n template. */
  values?: Record<string, string>
  /** i18n key naming the keyring value the text refers to as `{name}`. */
  nameKey?: string
}

/** What the system keyring holds for the saved grant. A member left out means
 * it could not be read; no object at all means the grant has no slot yet
 * (a service being added). */
export type KeyringPresence = Pick<
  AuthStatusView,
  "client_secret_stored" | "private_key_stored"
> & {
  /** The edits moved the grant to another keyring slot while a value was
   * stored: that value will not be used after saving. */
  detached?: boolean
}

function scopeSet(text: string): string {
  return [...new Set(parseScopeList(text))].sort().join(" ")
}

/** Whether an edit moves the grant to another keyring slot. The slot is
 * keyed by URL, client identity, scopes, resource, audience, and credential
 * profile — the same members as the backend's credential key. */
export function movesKeyringSlot(saved: ServiceConfigFields, edited: ServiceConfigFields): boolean {
  return (
    saved.url.trim() !== edited.url.trim() ||
    saved.oauthStrategy !== edited.oauthStrategy ||
    saved.oauthClientId.trim() !== edited.oauthClientId.trim() ||
    saved.oauthClientMetadataUrl.trim() !== edited.oauthClientMetadataUrl.trim() ||
    // The backend sorts and dedups the scopes of a key.
    scopeSet(saved.oauthScopes) !== scopeSet(edited.oauthScopes) ||
    ["resource", "audience", "credential_profile"].some(
      (key) => saved.oauthAdvanced[key] !== edited.oauthAdvanced[key],
    )
  )
}

export type KeyringCredential = "secret" | "privateKey"

/** What the next save does with one keyring value. */
export type KeyringEdit = "save" | "remove" | "keep"

/** The typed value and the queued removal of one keyring value. */
export type KeyringValueState = { value: string; clear: boolean }

export function keyringValue(
  fields: ServiceConfigFields,
  credential: KeyringCredential,
): KeyringValueState {
  return credential === "secret"
    ? { value: fields.oauthClientSecret, clear: fields.oauthClearClientSecret }
    : { value: fields.oauthPrivateKey, clear: fields.oauthClearPrivateKey }
}

/** A typed value replaces the stored one on save; a queued removal deletes
 * it. Typing cancels a queued removal. */
export function keyringEdit({ value, clear }: KeyringValueState): KeyringEdit {
  if (value.trim()) return "save"
  return clear ? "remove" : "keep"
}

export function getKeyringEdit(
  fields: ServiceConfigFields,
  credential: KeyringCredential,
): KeyringEdit {
  return keyringEdit(keyringValue(fields, credential))
}

/** Which keyring values the selected grant authenticates with. */
export function usesKeyring(fields: ServiceConfigFields): Record<KeyringCredential, boolean> {
  const secretMethod = fields.oauthClientAuthMethod !== "none"
  switch (fields.authMethod) {
    case "oauth":
      return {
        secret: fields.oauthStrategy === "prereg" && secretMethod,
        privateKey: false,
      }
    case "client_credentials":
      return fields.oauthClientAuthMethod === "private_key_jwt"
        ? { secret: false, privateKey: true }
        : { secret: true, privateKey: false }
    case "jwt_bearer":
      return { secret: secretMethod, privateKey: true }
    default:
      return { secret: false, privateKey: false }
  }
}

const KEYRING_NAME_KEYS: Record<KeyringCredential, string> = {
  secret: "authPlanKeyringNameClientSecret",
  privateKey: "authPlanKeyringNamePrivateKey",
}

/** One keyring value of the plan: the pending edit, else the stored value,
 * else a warning that the grant has nothing to authenticate with (a service
 * being added is simply asked to enter it). */
function keyringPlanEntry(
  fields: ServiceConfigFields,
  credential: KeyringCredential,
  keyring: KeyringPresence | undefined,
): AuthPlanEntry | null {
  const nameKey = KEYRING_NAME_KEYS[credential]
  const stored =
    credential === "secret" ? keyring?.client_secret_stored : keyring?.private_key_stored
  switch (getKeyringEdit(fields, credential)) {
    case "save":
      return { kind: "step", key: "authPlanKeyringSaved", nameKey }
    case "remove":
      return { kind: "warning", key: "authPlanKeyringRemoved", nameKey }
    default:
      if (keyring?.detached) {
        return { kind: "warning", key: "authPlanKeyringDetached", nameKey }
      }
      if (stored) return { kind: "step", key: "authPlanKeyringStored", nameKey }
      // An unreadable keyring says nothing: no warning either way.
      if (keyring && stored === undefined) return null
      // A service being added has no slot yet: nothing is missing, the value
      // is simply still waiting to be entered.
      if (!keyring) return { kind: "warning", key: "authPlanKeyringEnter", nameKey }
      return { kind: "warning", key: "authPlanKeyringMissing", nameKey }
  }
}

/** Honest plan preview for the selected authentication method: what will
 * happen on connect / first sign-in, plus local blockers (mirroring the
 * backend's own validation rules) and warnings. The preview never claims
 * remote discovery results — it plans, it does not probe. */
export function getAuthPlan(
  fields: ServiceConfigFields,
  keyring?: KeyringPresence,
): {
  entries: AuthPlanEntry[]
  hasBlocker: boolean
} {
  const entries: AuthPlanEntry[] = []
  const plan = (entry: AuthPlanEntry | null) => {
    if (entry) entries.push(entry)
  }
  const headers = parseKvLines(fields.headersText)
  const authorizationKey = findHeader(headers, "authorization")
  const hasCredentialHeader =
    Boolean(authorizationKey) ||
    Object.keys(headers).some((name) =>
      ["proxy-authorization", "cookie", "x-api-key", "x-auth-token"].includes(
        name.trim().toLowerCase(),
      ),
    )

  switch (fields.authMethod) {
    case "auto": {
      entries.push({ kind: "step", key: "authPlanAutoStep1" })
      if (fields.resolvedGrant || fieldsHaveGrantIdentity(fields) || fields.oauthScopes.trim()) {
        entries.push({ kind: "step", key: "authPlanAutoStep2" })
      }
      entries.push({ kind: "step", key: "authPlanAutoStep3" })
      if (hasCredentialHeader) {
        entries.push({ kind: "warning", key: "authPlanHeaderConflict" })
      }
      break
    }
    case "none": {
      entries.push({ kind: "step", key: "authPlanNoneStep1" })
      entries.push({ kind: "step", key: "authPlanNoneStep2" })
      if (hasCredentialHeader) {
        entries.push({ kind: "warning", key: "authPlanNoneHeaderNote" })
      }
      break
    }
    case "bearer": {
      entries.push({
        kind: fields.bearerToken.trim() ? "step" : "warning",
        key: fields.bearerToken.trim() ? "authPlanBearerStep1" : "authPlanBearerEmpty",
      })
      entries.push({ kind: "step", key: "authPlanBearerStep2" })
      if (hasCredentialHeader) {
        entries.push({ kind: "warning", key: "authPlanHeaderConflict" })
      }
      break
    }
    case "oauth": {
      const clientId = fields.oauthClientId.trim()
      const metadataUrl = fields.oauthClientMetadataUrl.trim()
      switch (fields.oauthStrategy) {
        case "prereg":
          if (!clientId) {
            entries.push({ kind: "blocker", key: "authPlanPreregNeedsClientId" })
          }
          if (fields.oauthClientAuthMethod !== "none") {
            plan(keyringPlanEntry(fields, "secret", keyring))
          }
          break
        case "cimd":
          if (!isPlausibleCimdUrl(metadataUrl)) {
            entries.push({ kind: "blocker", key: "authPlanCimdUrlInvalid" })
          }
          if (fields.oauthClientAuthMethod !== "none") {
            entries.push({ kind: "blocker", key: "authPlanCimdPublicClient" })
          }
          break
        case "dcr":
          if (clientId || metadataUrl) {
            entries.push({ kind: "blocker", key: "authPlanDcrIdentityConflict" })
          }
          break
        case "auto":
          break
      }
      entries.push({ kind: "step", key: "authPlanOauthStep1" })
      entries.push({
        kind: "step",
        key: `authPlanOauthIdentity${
          fields.oauthStrategy === "prereg"
            ? "Prereg"
            : fields.oauthStrategy === "cimd"
              ? "Cimd"
              : fields.oauthStrategy === "dcr"
                ? "Dcr"
                : "Auto"
        }`,
        values: clientId ? { clientId } : metadataUrl ? { metadataUrl } : undefined,
      })
      if (fields.oauthScopes.trim()) {
        entries.push({
          kind: "step",
          key: "authPlanOauthScopes",
          values: { scopes: fields.oauthScopes.trim() },
        })
      } else {
        entries.push({ kind: "step", key: "authPlanOauthServerScopes" })
      }
      entries.push({ kind: "step", key: "authPlanOauthStep2" })
      if (authorizationKey) {
        entries.push({ kind: "warning", key: "authPlanHeaderConflict" })
      }
      break
    }
    case "client_credentials": {
      if (!fields.oauthClientId.trim() && !fields.oauthClientCredentials?.client_id) {
        entries.push({ kind: "blocker", key: "authPlanMachineNeedsClientId" })
      }
      const used = usesKeyring(fields)
      plan(keyringPlanEntry(fields, used.privateKey ? "privateKey" : "secret", keyring))
      entries.push({ kind: "step", key: "authPlanMachineStep1" })
      entries.push({ kind: "step", key: "authPlanMachineStep2" })
      if (authorizationKey) {
        entries.push({ kind: "warning", key: "authPlanHeaderConflict" })
      }
      break
    }
    case "jwt_bearer": {
      if (!fields.oauthClientId.trim() && !fields.oauthJwtBearer?.client_id) {
        entries.push({ kind: "blocker", key: "authPlanJwtBearerNeedsClientId" })
      }
      if (!fields.oauthSubject.trim() && !fields.oauthJwtBearer?.subject) {
        entries.push({ kind: "blocker", key: "authPlanJwtBearerNeedsSubject" })
      }
      if (!fields.oauthTokenEndpoint.trim() && !fields.oauthJwtBearer?.token_endpoint) {
        entries.push({ kind: "blocker", key: "authPlanJwtBearerNeedsTokenEndpoint" })
      }
      plan(keyringPlanEntry(fields, "privateKey", keyring))
      if (fields.oauthClientAuthMethod !== "none") {
        plan(keyringPlanEntry(fields, "secret", keyring))
      }
      entries.push({ kind: "step", key: "authPlanJwtBearerStep1" })
      entries.push({ kind: "step", key: "authPlanJwtBearerStep2" })
      entries.push({ kind: "step", key: "authPlanJwtBearerStep3" })
      if (authorizationKey) {
        entries.push({ kind: "warning", key: "authPlanHeaderConflict" })
      }
      break
    }
  }

  return {
    entries,
    hasBlocker: entries.some((entry) => entry.kind === "blocker"),
  }
}

/** Same rule as the backend: HTTPS with a host and a non-root path. */
function isPlausibleCimdUrl(value: string): boolean {
  try {
    const url = new URL(value)
    return url.protocol === "https:" && url.hostname.length > 0 && url.pathname !== "/"
  } catch {
    return false
  }
}
