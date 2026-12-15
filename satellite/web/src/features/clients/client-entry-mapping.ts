import type { ClientEntrySchema } from "@/lib/api"

/** The three shapes an MCP connection takes in a client's own schema. */
export type McpEntryKind = "stdio" | "http"

/** Editable, client-agnostic draft of one MCP entry. */
export type McpEntryDraft = {
  /** stdio: single command line (split into command + args by the mapper). */
  command: string
  /** http: endpoint URL. */
  url: string
  /** Both: `KEY=value` lines for the env / environment map. */
  envText: string
  /** http: `Header: value` lines. */
  headersText: string
}

export function emptyMcpEntryDraft(): McpEntryDraft {
  return { command: "", url: "", envText: "", headersText: "" }
}

/** Split a stdio command line into [executable, ...args] with quote support. */
export function splitCommandLine(value: string): string[] {
  const tokens: string[] = []
  for (const match of value.matchAll(/"([^"]*)"|'([^']*)'|(\S+)/g)) {
    tokens.push(match[1] ?? match[2] ?? match[3] ?? "")
  }
  return tokens
}

function parseLineMap(text: string): Record<string, string> {
  const out: Record<string, string> = {}
  for (const raw of text.split("\n")) {
    const line = raw.trim()
    if (!line) continue
    const sep = line.indexOf("=") >= 0 ? line.indexOf("=") : line.indexOf(":")
    if (sep <= 0) continue
    out[line.slice(0, sep).trim()] = line.slice(sep + 1).trim()
  }
  return out
}

/** A type value whose required field is `url` (remote) vs `command` (local). */
function isRemoteType(schema: ClientEntrySchema, kind: McpEntryKind): boolean | null {
  const remote = Object.entries(schema.type_map).find(([, field]) => field === "url")
  const local = Object.entries(schema.type_map).find(([, field]) => field === "command")
  if (kind === "http") {
    if (remote) return true
    if (local) return false
    return schema.gateway_url_key != null
  }
  if (local) return true
  if (remote) return false
  return null
}

/**
 * Map a draft into the client's native entry object, honouring every rule the
 * plugin manifest declares: supported fields, command shape (string vs array),
 * env key, and the remote type member. Fields the client does not accept are
 * dropped so the written entry never trips the unsupported-field guard.
 */
export function draftToEntry(
  schema: ClientEntrySchema,
  kind: McpEntryKind,
  draft: McpEntryDraft,
): Record<string, unknown> {
  const supported = new Set(schema.supported_fields)
  const entry: Record<string, unknown> = {}
  const remote = isRemoteType(schema, kind)

  // Remote fixed members (e.g. { type = "http" } / { type = "remote", enabled = true })
  // land first so explicit fields below can override them.
  if (remote !== false) {
    for (const [key, value] of Object.entries(schema.gateway_extra)) {
      if (supported.has(key) || key === "type") entry[key] = value
    }
  }

  if (kind === "http") {
    const urlKey = schema.gateway_url_key ?? "url"
    if (supported.has(urlKey) && draft.url.trim()) entry[urlKey] = draft.url.trim()
  } else {
    const parts = splitCommandLine(draft.command.trim())
    if (parts.length) {
      if (schema.command_shape === "array" && supported.has("command")) {
        entry.command = parts
      } else if (supported.has("command")) {
        entry.command = parts[0]
        if (parts.length > 1 && supported.has("args")) entry.args = parts.slice(1)
      }
    }
  }

  const env = parseLineMap(draft.envText)
  if (Object.keys(env).length && supported.has(schema.env_key)) {
    entry[schema.env_key] = env
  }
  if (kind === "http") {
    const headers = parseLineMap(draft.headersText)
    if (Object.keys(headers).length && supported.has("headers")) {
      entry.headers = headers
    }
  }

  return entry
}

/** Whether this schema can express the given kind at all. */
export function schemaSupportsKind(schema: ClientEntrySchema, kind: McpEntryKind): boolean {
  if (kind === "http") {
    return (
      schema.gateway_url_key != null ||
      schema.supported_fields.includes("url") ||
      Object.values(schema.type_map).includes("url")
    )
  }
  return (
    schema.supported_fields.includes("command") ||
    Object.values(schema.type_map).includes("command")
  )
}
