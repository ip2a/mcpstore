import type { ScopeSummary, ScopeView } from "@/lib/api"

/** Tab id for All / Store / agent scopes (same shape as Services). */
export type ScopeTabId = "all" | "store" | string

export function scopeIdFromSummary(summary: ScopeSummary): ScopeTabId {
  return summary.scope.type === "agent" ? summary.scope.agent_id : summary.scope.type
}

export function scopeTitleFromSummary(
  summary: ScopeSummary,
  t: (key: string) => string,
): string {
  if (summary.scope.type === "all") return t("filterAll")
  if (summary.scope.type === "store") return t("store")
  if (summary.scope.type === "agent") return summary.scope.agent_id
  return scopeIdFromSummary(summary)
}

export function selectedScopeFromId(scopeId: ScopeTabId): ScopeView {
  if (scopeId === "all") return { type: "all" }
  if (scopeId === "store") return { type: "store" }
  return { type: "agent", agent_id: scopeId }
}

export function scopeTabIdFromView(view: ScopeView): ScopeTabId {
  return view.type === "agent" ? view.agent_id : view.type
}

export function scopeLabelFromView(
  view: ScopeView,
  t: (key: string, vars?: Record<string, string>) => string,
): string {
  if (view.type === "all") return t("allScopes")
  if (view.type === "store") return t("storeScope")
  return `${t("agentScope")} ${view.agent_id || "-"}`
}
