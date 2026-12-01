/** Header names whose values are credentials (bearer tokens, cookies, API
 * keys). Matched case-insensitively against configured request headers to
 * decide whether a service already carries explicit credentials. Ordinary
 * business headers (trace ids, content types, ...) are not credentials and
 * never block the first-login pathway. */
const CREDENTIAL_HEADER_NAMES = new Set([
  "authorization",
  "proxy-authorization",
  "cookie",
  "x-api-key",
  "x-auth-token",
])

/** True when the service carries explicit credentials (auth config or a
 * credential header). Explicit configuration is never switched to a different
 * mechanism by the panel. */
export function hasExplicitCredentials(effectiveConfig: unknown): boolean {
  if (
    !effectiveConfig ||
    typeof effectiveConfig !== "object" ||
    Array.isArray(effectiveConfig)
  ) {
    return false
  }
  const config = effectiveConfig as { auth?: unknown; headers?: unknown }
  if (config.auth !== null && config.auth !== undefined) return true
  const headers = config.headers
  if (!headers || typeof headers !== "object" || Array.isArray(headers)) {
    return false
  }
  return Object.keys(headers).some((name) =>
    CREDENTIAL_HEADER_NAMES.has(name.trim().toLowerCase()),
  )
}
