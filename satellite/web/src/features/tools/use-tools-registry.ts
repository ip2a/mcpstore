import { useEffect, useMemo, useState } from "react"

import { useMcpRegistryEntries } from "@/features/mcp-registry/use-mcp-registry-entries"
import { useScopeToolsQuery } from "@/features/tools/queries"
import {
  clearInstanceToolPolicy,
  listInstanceTools,
  setInstanceToolPolicy,
  type AgentItem,
  type ServiceInstance,
  type ToolInfo,
  type ToolVisibilityFilter,
} from "@/lib/api"

function scopeKey({ scope }: ServiceInstance) {
  return scope.type === "store" ? "store" : `agent:${scope.agent_id}`
}

export function useToolsRegistry({
  agents,
  services,
}: {
  agents: AgentItem[]
  services: ServiceInstance[]
}) {
  const [scopeKeys, setScopeKeys] = useState<string[] | null>(null)
  const [visibilityFilter, setVisibilityFilter] = useState<ToolVisibilityFilter | "none">(
    "available",
  )
  // Keep the shared registry on All: one aggregate query covers any union of scopes.
  const registry = useMcpRegistryEntries<ToolInfo & { instance_id: string }>({
    agents,
    services,
    useScopeQuery: (view) =>
      // biome-ignore lint/correctness/useHookAtTopLevel: invoked unconditionally at the top of useMcpRegistryEntries during render
      useScopeToolsQuery(view, visibilityFilter === "none" ? "available" : visibilityFilter),
    matchQuery: matchesToolQuery,
    noun: "tools",
  })
  const scopedInstances = useMemo(() => {
    if (scopeKeys === null) return registry.scopeInstances
    const keys = new Set(scopeKeys)
    return registry.scopeInstances.filter((instance) => keys.has(scopeKey(instance)))
  }, [registry.scopeInstances, scopeKeys])
  const scopeInstances = useMemo(() => {
    if (visibilityFilter === "none") return []
    if (visibilityFilter === "all") return scopedInstances
    const withMatchingTools = new Set(registry.entries.map(({ instance }) => instance.instance_id))
    return scopedInstances.filter((instance) => withMatchingTools.has(instance.instance_id))
  }, [scopedInstances, visibilityFilter, registry.entries])
  const visibleIds = useMemo(
    () => new Set(scopeInstances.map((instance) => instance.instance_id)),
    [scopeInstances],
  )
  const { instanceId, setInstanceId, reload } = registry
  useEffect(() => {
    if (!registry.loading && instanceId !== "all" && !visibleIds.has(instanceId))
      setInstanceId("all")
  }, [registry.loading, instanceId, visibleIds, setInstanceId])

  async function setToolAvailability(
    instance: ServiceInstance,
    tool: { name: string },
    available: boolean,
  ) {
    const current = await listInstanceTools(instance, "available")
    const names = current.map((candidate) => candidate.name).filter((name) => name !== tool.name)
    if (available) names.push(tool.name)
    await setInstanceToolPolicy(instance, names)
    await reload()
  }

  async function clearToolPolicy(instance: ServiceInstance) {
    await clearInstanceToolPolicy(instance)
    await reload()
  }

  return {
    agentIds: registry.agentIds,
    error: registry.error,
    errorMessage: registry.errorMessage,
    loading: registry.loading,
    instanceId,
    setInstanceId,
    query: registry.query,
    setQuery: registry.setQuery,
    serviceTabsPrefs: registry.serviceTabsPrefs,
    allInstances: registry.scopeInstances,
    scopedInstances,
    scopeInstances,
    scopeKeys,
    setScopeKeys,
    activeFilterCount: Number(scopeKeys !== null) + Number(visibilityFilter !== "available"),
    clearToolPolicy,
    loadTools: reload,
    setToolAvailability,
    setVisibilityFilter,
    visibilityFilter,
    visibleTools: registry.visibleEntries
      .filter(({ instance }) => visibleIds.has(instance.instance_id))
      .map(({ instance, entry }) => ({ instance, tool: entry })),
  }
}

function matchesToolQuery(instance: ServiceInstance, tool: ToolInfo, query: string) {
  const needle = query.trim().toLowerCase()
  if (!needle) return true
  const scopeLabel = instance.scope.type === "store" ? "store" : instance.scope.agent_id
  const text =
    `${tool.name} ${tool.description} ${instance.service_name} ${scopeLabel}`.toLowerCase()
  return text.includes(needle)
}
