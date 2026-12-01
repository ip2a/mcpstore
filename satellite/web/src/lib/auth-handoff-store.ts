// Durable per-service auth handoff state, deliberately outside the React
// tree. The first-login flow patches auth config then invalidates instance
// queries, which can remount/swap the panel component while the browser
// handoff is in flight; component state would drop the URL or the error
// (lost handoff, blank popup, invisible failures). This store survives
// mounts, so the handoff card and the auth/start error render again after
// any refetch settles.

export type AuthHandoffEntry = {
  /** Validated authorization URL from the latest start/scope-upgrade call. */
  url: string | null
  /** Durable inline error from the latest failed auth/start call. */
  error: string | null
}

const EMPTY: AuthHandoffEntry = { url: null, error: null }

const entries = new Map<string, AuthHandoffEntry>()
const listeners = new Set<() => void>()

export function authHandoffKey(addr: { service_name: string; scope: unknown }, host: string): string {
  return JSON.stringify([host, addr.service_name, addr.scope])
}

function update(key: string, patch: Partial<AuthHandoffEntry>) {
  entries.set(key, { ...(entries.get(key) ?? EMPTY), ...patch })
  for (const listener of listeners) listener()
}

export function getAuthHandoff(key: string): AuthHandoffEntry {
  return entries.get(key) ?? EMPTY
}

export function setAuthHandoffUrl(key: string, url: string) {
  update(key, { url, error: null })
}

export function setAuthHandoffError(key: string, message: string) {
  update(key, { error: message })
}

export function clearAuthHandoffError(key: string) {
  update(key, { error: null })
}

export function clearAuthHandoff(key: string) {
  if (entries.delete(key)) {
    for (const listener of listeners) listener()
  }
}

export function subscribeAuthHandoff(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}
