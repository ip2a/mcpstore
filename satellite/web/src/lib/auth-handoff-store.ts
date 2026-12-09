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
  /** Epoch ms when a login last completed successfully (token exchanged).
   * Used to detect "signed in but the server still rejects the connection". */
  settledAt: number | null
  /** Epoch ms when the user dismissed the sign-in prompt for this session. */
  dismissedAt: number | null
}

const EMPTY: AuthHandoffEntry = {
  url: null,
  error: null,
  settledAt: null,
  dismissedAt: null,
}

const entries = new Map<string, AuthHandoffEntry>()
const listeners = new Set<() => void>()

export function authHandoffKey(
  addr: { service_name: string; scope: unknown },
  host: string,
): string {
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

export function markAuthHandoffSettled(key: string) {
  update(key, { settledAt: Date.now() })
}

export function dismissAuthHandoffPrompt(key: string) {
  update(key, { dismissedAt: Date.now() })
}

export function clearAuthHandoff(key: string) {
  // Nothing was ever handed off under this key: no entry to reset, and no
  // listener to wake.
  if (!entries.has(key)) return
  // The entry (with settledAt) is kept: "signed in but still rejected"
  // detection needs the last successful login time even after the handoff
  // card is gone. Only the flow artifacts are reset; a fresh dismissal is
  // also cleared so a new prompt can appear.
  update(key, { url: null, error: null, dismissedAt: null })
}

export function subscribeAuthHandoff(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}
