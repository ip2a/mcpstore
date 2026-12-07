// Authorization URLs returned by the backend must be plain http(s) links:
// anything else (javascript:, data:, file:, …) would be executed or resolved
// inside the user's browser context. Plain http is only trusted on loopback
// hosts, where self-hosted providers legitimately serve without TLS.
const LOOPBACK_HOSTS = new Set(["127.0.0.1", "localhost", "::1", "[::1]"])

export function isSafeAuthUrl(raw: string): boolean {
  let url: URL
  try {
    url = new URL(raw)
  } catch {
    return false
  }
  if (url.protocol === "https:") return true
  return url.protocol === "http:" && LOOPBACK_HOSTS.has(url.hostname.toLowerCase())
}
