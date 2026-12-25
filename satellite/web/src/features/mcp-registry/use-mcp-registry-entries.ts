import { useMemo } from "react"
import { toast } from "sonner"
import type { UseQueryResult } from "@tanstack/react-query"

import { useMcpRegistryScope } from "@/features/mcp-registry/use-mcp-registry-scope"
import type { AgentItem, ScopeCatalogPage, ScopeView, ServiceInstance } from "@/lib/api"

/**
 * Shared list engine for the tools/resources/prompts registries: scope
 * selection + ONE scope-catalog query (backend aggregation; entries carry
 * their instance identity) + query filtering + reload. Per-instance tabs are
 * filtered client-side — switching tabs never refetches.
 */
export function useMcpRegistryEntries<T extends { instance_id: string }>({
  agents,
  services,
  useScopeQuery,
  matchQuery,
  noun,
}: {
  agents: AgentItem[]
  services: ServiceInstance[]
  useScopeQuery: (view: ScopeView) => UseQueryResult<ScopeCatalogPage<T>, Error>
  matchQuery: (instance: ServiceInstance, entry: T, query: string) => boolean
  noun: string
}) {
  const scopeState = useMcpRegistryScope({ agents, services })
  const entryQuery = useScopeQuery({ type: "all" })
  const instanceById = useMemo(
    () => new Map(scopeState.scopeInstances.map((instance) => [instance.instance_id, instance])),
    [scopeState.scopeInstances],
  )
  const entries = useMemo(
    () =>
      (entryQuery.data?.entries || []).flatMap((entry) => {
        const instance = instanceById.get(entry.instance_id)
        return instance ? [{ instance, entry }] : []
      }),
    [entryQuery.data, instanceById],
  )

  // Only show error if the catalog query or the service list itself failed.
  // Backend may skip individual instances (disconnected / auth pending); those
  // are expected and not surfaced as a page warning.
  const queryError = entryQuery.error ?? scopeState.scopeServicesQuery.error
  const errorMessage = queryError
    ? queryError instanceof Error
      ? queryError.message
      : String(queryError)
    : `Failed to load ${noun}`
  const loading = entryQuery.isFetching || scopeState.scopeServicesQuery.isFetching

  async function reload() {
    try {
      const results = await Promise.allSettled([
        scopeState.scopeServicesQuery.refetch(),
        entryQuery.refetch(),
      ])
      const rejected = results.find(
        (result): result is PromiseRejectedResult => result.status === "rejected",
      )
      if (rejected) throw rejected.reason
    } catch (err) {
      toast.error(err instanceof Error ? err.message : `Failed to load ${noun}`)
    }
  }

  // Content area follows the active service tab; the tab strip itself stays on
  // selectedInstances. "all" (or a stale id) shows the whole scope selection.
  const visibleInstanceIds = useMemo(() => {
    const selected = new Set(scopeState.selectedInstances.map((instance) => instance.instance_id))
    if (scopeState.instanceId !== "all" && selected.has(scopeState.instanceId)) {
      return new Set([scopeState.instanceId])
    }
    return selected
  }, [scopeState.instanceId, scopeState.selectedInstances])
  const visibleEntries = entries.filter(
    ({ instance, entry }) =>
      visibleInstanceIds.has(instance.instance_id) && matchQuery(instance, entry, scopeState.query),
  )

  return {
    ...scopeState,
    entries,
    error: queryError,
    errorMessage,
    loading,
    reload,
    visibleEntries,
  }
}
