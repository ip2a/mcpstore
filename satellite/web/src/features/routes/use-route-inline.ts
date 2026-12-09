import { useMemo } from "react"
import { useQueryClient } from "@tanstack/react-query"
import { toast } from "sonner"

import {
  usePromptRoutesQuery,
  useResourceRoutesQuery,
  useSetPromptRoute,
  useSetResourceRoute,
} from "@/features/routes/queries"
import type {
  PromptInfo,
  PromptRoutePatch,
  PromptRouteRule,
  ResourceRoutePatch,
  ResourceRouteRule,
  ScopeRef,
} from "@/lib/api"
import { useI18n } from "@/lib/i18n-context"
import { queryKeys } from "@/lib/query-keys"

type RouteRule = PromptRouteRule | ResourceRouteRule

function sameScope(a: ScopeRef, b: ScopeRef) {
  return (
    a.type === b.type && (a.type === "store" || a.agent_id === (b as { agent_id: string }).agent_id)
  )
}

function ruleMimeType(rule: RouteRule | null | undefined) {
  return rule && "mime_type" in rule ? rule.mime_type : undefined
}

function ruleOriginalName(rule: RouteRule | null | undefined, componentKey?: string) {
  return (rule && "prompt_name" in rule ? rule.prompt_name : null) || componentKey || ""
}

/** Full-replace body: keep fields the inline editors are not touching. */
function bodyFromRule(rule: RouteRule | null | undefined): Record<string, unknown> {
  if (!rule) return {}
  const body: Record<string, unknown> = {}
  for (const field of [
    "display_name",
    "description",
    "meta",
    "annotations",
    "icons",
    "tags",
    "enabled",
    "mime_type",
  ] as const) {
    if (field in rule) body[field] = (rule as Record<string, unknown>)[field]
  }
  return body
}

type SaveExtras = {
  /** Gateway visibility: false hides this component from the catalog. */
  enabled?: boolean
}

/**
 * Hover-edit save layer for the prompt / resource detail pages — the same
 * pattern as `useToolInlineRoute`, generalized per kind. Prompt display-name
 * saves rewrite the projected `name`, so callers may pass
 * `onDisplayNameApplied` to follow the projected key.
 */
export function useRouteInline(
  kind: "prompt" | "resource",
  serviceName: string | undefined,
  componentKey: string | undefined,
  scope: ScopeRef | undefined,
  options?: { onDisplayNameApplied?: (projectedName: string) => void },
) {
  const { t } = useI18n()
  const client = useQueryClient()
  const enabled = Boolean(serviceName && componentKey && scope)
  const prompts = usePromptRoutesQuery(enabled && kind === "prompt")
  const resources = useResourceRoutesQuery(enabled && kind === "resource")
  const setPrompt = useSetPromptRoute(serviceName || "", componentKey || "", scope)
  const setResource = useSetResourceRoute(serviceName || "", componentKey || "", scope)

  const rule = useMemo(() => {
    if (!enabled || !serviceName || !componentKey || !scope) return null
    const routes = (kind === "prompt" ? prompts.data?.routes : resources.data?.routes) || []
    return (
      (routes as RouteRule[]).find((item) => {
        if (item.service_name !== serviceName || !sameScope(item.scope, scope)) return false
        if (kind === "prompt") {
          const promptRule = item as PromptRouteRule
          return promptRule.prompt_name === componentKey || promptRule.display_name === componentKey
        }
        return (item as ResourceRouteRule).uri === componentKey
      }) || null
    )
  }, [enabled, kind, serviceName, componentKey, scope, prompts.data, resources.data])

  const originalName = ruleOriginalName(rule, componentKey)
  const projectedName = rule?.display_name?.trim() || originalName

  function patchPromptsCache(nextName: string, description?: string) {
    if (!serviceName || !scope || !componentKey) return
    const addr = { service_name: serviceName, scope }
    client.setQueriesData<PromptInfo[]>({ queryKey: queryKeys.instancePrompts(addr) }, (prev) =>
      prev?.map((item) =>
        item.name === componentKey
          ? { ...item, name: nextName, ...(description !== undefined ? { description } : {}) }
          : item,
      ),
    )
  }

  async function refresh() {
    if (!serviceName || !scope) return
    await Promise.all([
      client.invalidateQueries({ queryKey: queryKeys.routes(kind) }),
      client.invalidateQueries({
        queryKey: queryKeys.instance({ service_name: serviceName, scope }),
      }),
      // Catalog pages use the scope aggregate (`scopePrompts` / `scopeResources`).
      client.invalidateQueries({ queryKey: queryKeys.scopes }),
    ])
  }

  async function commit(body: Record<string, unknown>) {
    if (kind === "prompt") await setPrompt.mutateAsync(body as PromptRoutePatch)
    else await setResource.mutateAsync(body as ResourceRoutePatch)
  }

  async function saveDisplayName(next: string, extras?: SaveExtras) {
    const body = bodyFromRule(rule)
    const trimmed = next.trim()
    if (trimmed) body.display_name = trimmed
    else delete body.display_name
    if (extras?.enabled !== undefined) body.enabled = extras.enabled
    await commit(body)
    // Patch cache + rewrite route before refetch so the detail view never
    // briefly resolves to "not found" under the old key.
    if (kind === "prompt") {
      patchPromptsCache(trimmed || originalName)
      options?.onDisplayNameApplied?.(trimmed || originalName)
    }
    await refresh()
    toast.success(t("saved"))
  }

  async function saveDescription(next: string) {
    const body = bodyFromRule(rule)
    body.description = next
    await commit(body)
    if (kind === "prompt") patchPromptsCache(projectedName, next)
    await refresh()
    toast.success(t("saved"))
  }

  async function saveIcons(next: string): Promise<boolean | undefined> {
    const body = bodyFromRule(rule)
    const text = next.trim()
    if (text) {
      try {
        body.icons = JSON.parse(text)
      } catch {
        toast.error(t("invalidJson"))
        return false
      }
    } else {
      delete body.icons
    }
    await commit(body)
    await refresh()
    toast.success(t("saved"))
  }

  async function saveMimeType(next: string) {
    const body = bodyFromRule(rule)
    const trimmed = next.trim()
    if (trimmed) body.mime_type = trimmed
    else delete body.mime_type
    await commit(body)
    await refresh()
    toast.success(t("saved"))
  }

  return {
    enabled,
    /** Gateway visibility for this route (`enabled=false` hides from catalog). */
    routeEnabled: rule?.enabled !== false,
    rule,
    originalName,
    busy:
      setPrompt.isPending ||
      setResource.isPending ||
      ((kind === "prompt" ? prompts : resources).isPending && !rule),
    nameOverridden: Boolean(rule?.display_name?.trim()),
    descriptionOverridden: rule?.description != null,
    iconsOverridden: rule?.icons != null,
    mimeOverridden: ruleMimeType(rule) != null,
    saveDisplayName,
    saveDescription,
    saveIcons,
    saveMimeType,
  }
}

/** Serialize the effective icons value for inline display / dialog draft. */
export function routeIconsText(icons: unknown) {
  return icons == null ? "" : JSON.stringify(icons)
}
