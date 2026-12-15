import type { ServiceState } from "@/lib/api"

import { isRecord } from "@/features/services/service-config-draft"

export function effectiveAuthMethod(config: unknown) {
  if (!isRecord(config)) return "auto"
  const method = config.auth_method
  if (
    method === "none" ||
    method === "bearer" ||
    method === "oauth" ||
    method === "client_credentials" ||
    method === "jwt_bearer"
  )
    return method
  const type = isRecord(config.auth) ? config.auth.type : undefined
  if (type === "oauth_authorization_code") return "oauth"
  if (type === "oauth_client_credentials") return "client_credentials"
  if (type === "oauth_jwt_bearer") return "jwt_bearer"
  return "auto"
}

export type ServiceDisplayStatus =
  | "connected"
  | "connecting"
  | "disconnected"
  | "auth_required"
  | "error"

export function deriveServiceDisplayStatus(
  state: ServiceState,
  config?: unknown,
): ServiceDisplayStatus {
  if (state.desired === "stopped") return "disconnected"
  if (
    state.phase === "stopped" &&
    (state.failure?.code === "connection_auth_required" ||
      (!state.failure && state.auth.status === "unauthenticated"))
  ) {
    const method = effectiveAuthMethod(config)
    if (method === "auto" || method === "oauth") return "auth_required"
  }
  if (state.recovery.status === "exhausted") return "error"
  if (
    state.phase === "starting" ||
    state.recovery.status === "waiting" ||
    state.recovery.status === "probing"
  ) {
    return "connecting"
  }
  if (state.health === "unhealthy") return "error"
  if (state.phase === "running") return "connected"
  return "disconnected"
}

export function isServiceConnected(state?: ServiceState) {
  return state ? deriveServiceDisplayStatus(state) === "connected" : false
}

export function isServiceConnecting(state?: ServiceState) {
  return state ? deriveServiceDisplayStatus(state) === "connecting" : false
}

/** True while the list should poll a bit faster (connect / disconnect / recovery). */
export function isServiceTransitioning(state?: ServiceState) {
  if (!state) return false
  return state.phase === "stopping" || isServiceConnecting(state)
}
