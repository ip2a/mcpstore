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

/** Finer view for Sessions status chip / detail — readiness-first. */
export type ServiceStatusKind =
  | "ready"
  | "syncing"
  | "connecting"
  | "retrying"
  | "auth_required"
  | "error"
  | "disconnected"

export type ServiceStatusView = {
  kind: ServiceStatusKind
  /** List/button coarse status (unchanged callers). */
  display: ServiceDisplayStatus
  titleKey: string
  /** Short line for the left chip and header meta (not the long failure text). */
  summaryKey: string
  summaryParams?: Record<string, string | number>
  /** Long failure / diagnostic prose for the detail body (optional). */
  detail: string | null
  usable: boolean
  nextStepKey: string | null
  rows: Array<{ labelKey: string; value: string }>
}

export function deriveServiceDisplayStatus(
  state: ServiceState,
  config?: unknown,
): ServiceDisplayStatus {
  return explainServiceStatus(state, config).display
}

export function explainServiceStatus(
  state: ServiceState,
  config?: unknown,
  opts?: { intentConnecting?: boolean },
): ServiceStatusView {
  const failureMsg = state.failure?.message?.trim() || ""
  const toolCount = state.tools.items?.length ?? 0
  const authStatus = state.auth.status
  const recovery = state.recovery
  const rows = statusRows(state)

  if (state.desired === "stopped" && state.phase === "stopped" && !opts?.intentConnecting) {
    return view({
      kind: "disconnected",
      display: "disconnected",
      titleKey: "statusTitleDisconnected",
      summaryKey: "statusSummaryStopped",
      detail: failureMsg || null,
      usable: false,
      nextStepKey: failureMsg ? "statusNextReconnect" : null,
      rows,
    })
  }

  if (
    state.phase === "stopped" &&
    (state.failure?.code === "connection_auth_required" ||
      (!state.failure && authStatus === "unauthenticated"))
  ) {
    const method = effectiveAuthMethod(config)
    if (method === "auto" || method === "oauth") {
      return view({
        kind: "auth_required",
        display: "auth_required",
        titleKey: "statusTitleSignInRequired",
        summaryKey: "statusSummaryAuthRequired",
        detail: failureMsg || null,
        usable: false,
        nextStepKey: "statusNextSignIn",
        rows,
      })
    }
  }

  if (recovery.status === "exhausted") {
    return view({
      kind: "error",
      display: "error",
      titleKey: "statusTitleConnectionFailed",
      summaryKey: "statusSummaryRetryExhausted",
      detail: failureMsg || null,
      usable: false,
      nextStepKey: "statusNextReconnect",
      rows,
    })
  }

  if (recovery.status === "waiting" || recovery.status === "probing") {
    const attempt = "attempt" in recovery ? recovery.attempt : 0
    return view({
      kind: "retrying",
      display: "connecting",
      titleKey: "statusTitleRetrying",
      summaryKey: "statusSummaryRetryingAttempt",
      summaryParams: { attempt },
      detail: failureMsg || null,
      usable: false,
      nextStepKey: null,
      rows,
    })
  }

  if (opts?.intentConnecting || state.phase === "starting") {
    return view({
      kind: "connecting",
      display: "connecting",
      titleKey: "statusTitleConnecting",
      summaryKey: "statusSummaryEstablishing",
      detail: null,
      usable: false,
      nextStepKey: null,
      rows,
    })
  }

  if (state.health === "unhealthy") {
    return view({
      kind: "error",
      display: "error",
      titleKey: "statusTitleConnectionFailed",
      summaryKey: "statusSummaryUnhealthy",
      detail: failureMsg || null,
      usable: false,
      nextStepKey: "statusNextReconnect",
      rows,
    })
  }

  if (state.phase === "running") {
    if (state.readiness.status === "ready" || state.tools.status === "ready") {
      return view({
        kind: "ready",
        display: "connected",
        titleKey: "statusTitleReady",
        summaryKey: toolCount > 0 ? "statusSummaryToolsReady" : "statusSummaryReady",
        summaryParams: { count: toolCount },
        detail: null,
        usable: true,
        nextStepKey: null,
        rows,
      })
    }
    if (state.tools.status === "syncing" || state.readiness.reason === "tools_not_ready") {
      return view({
        kind: "syncing",
        display: "connected",
        titleKey: "statusTitleSyncing",
        summaryKey: "statusSummarySyncingTools",
        detail: null,
        usable: false,
        nextStepKey: null,
        rows,
      })
    }
    return view({
      kind: "syncing",
      display: "connected",
      titleKey: "statusTitleConnected",
      summaryKey: "statusSummaryConnected",
      detail: null,
      usable: false,
      nextStepKey: null,
      rows,
    })
  }

  if (state.phase === "stopping") {
    return view({
      kind: "disconnected",
      display: "disconnected",
      titleKey: "statusTitleDisconnected",
      summaryKey: "statusSummaryStopping",
      detail: null,
      usable: false,
      nextStepKey: null,
      rows,
    })
  }

  return view({
    kind: "disconnected",
    display: "disconnected",
    titleKey: "statusTitleDisconnected",
    summaryKey: "statusSummaryStopped",
    detail: failureMsg || null,
    usable: false,
    nextStepKey: failureMsg ? "statusNextReconnect" : null,
    rows,
  })
}

function view(input: ServiceStatusView): ServiceStatusView {
  return input
}

function statusRows(state: ServiceState): ServiceStatusView["rows"] {
  const recovery =
    state.recovery.status === "idle"
      ? "idle"
      : state.recovery.status === "exhausted"
        ? `exhausted (${state.recovery.attempts})`
        : `${state.recovery.status} #${"attempt" in state.recovery ? state.recovery.attempt : "—"}`
  const rows: ServiceStatusView["rows"] = [
    { labelKey: "statusRowPhase", value: state.phase },
    { labelKey: "statusRowHealth", value: state.health },
    { labelKey: "statusRowAuth", value: state.auth.status },
    {
      labelKey: "statusRowTools",
      value: `${state.tools.status}${state.tools.items?.length ? ` · ${state.tools.items.length}` : ""}`,
    },
    {
      labelKey: "statusRowReadiness",
      value: `${state.readiness.status} · ${state.readiness.reason}`,
    },
    { labelKey: "statusRowRecovery", value: recovery },
  ]
  // Code/phase only — full message lives in `detail`, not duplicated here.
  if (state.failure) {
    rows.push({
      labelKey: "statusRowFailure",
      value: `${state.failure.phase} · ${state.failure.code}`,
    })
  }
  return rows
}

export function isServiceConnected(state?: ServiceState) {
  return state ? deriveServiceDisplayStatus(state) === "connected" : false
}

export function isServiceConnecting(state?: ServiceState) {
  return state ? deriveServiceDisplayStatus(state) === "connecting" : false
}

/** True while the list should poll a bit faster (connect / disconnect / recovery / tool sync). */
export function isServiceTransitioning(state?: ServiceState) {
  if (!state) return false
  if (state.phase === "stopping") return true
  if (isServiceConnecting(state)) return true
  // Running but not ready yet — keep polling until tools/readiness settle.
  if (
    state.phase === "running" &&
    (state.tools.status === "syncing" ||
      state.readiness.reason === "tools_not_ready" ||
      state.readiness.status !== "ready")
  ) {
    return true
  }
  return false
}
