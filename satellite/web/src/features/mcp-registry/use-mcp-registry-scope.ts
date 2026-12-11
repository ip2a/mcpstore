import { useEffect, useMemo, useState } from "react"

import { getAgentId } from "@/features/agents/model"
import { useScopeServicesQuery } from "@/features/agents/queries"
import {
  filterAndSortScopeInstances,
  parseServiceTabsPrefs,
  type ServiceTabsPrefs,
} from "@/features/mcp-registry/service-tabs-prefs"
import { useSettingsMetaQuery } from "@/features/settings/queries"
import type { AgentItem, ScopeView, ServiceInstance } from "@/lib/api"

/** Scope filter key: "store" or "agent:<id>"; null means All. */
export function scopeKeyOf({ scope }: ServiceInstance) {
  return scope.type === "store" ? "store" : `agent:${scope.agent_id}`
}

export function countActiveMcpRegistryFilters(filters: { scopeKeys: string[] | null }) {
  return filters.scopeKeys !== null ? 1 : 0
}

export function useMcpRegistryScope({
  agents,
  services: _services,
}: {
  agents: AgentItem[]
  services: ServiceInstance[]
}) {
  const agentIds = agents.map(getAgentId).filter(Boolean)
  // Primitives start from All scopes; service tabs are the primary filter.
  const [scopeKeys, setScopeKeys] = useState<string[] | null>(null)
  const [instanceId, setInstanceId] = useState("all")
  const [query, setQuery] = useState("")
  // Keep the shared registry query on All: one aggregate response covers any
  // union of scopes; scopeKeys only narrows the client-side list.
  const selectedScope: ScopeView = { type: "all" }
  const scopeServicesQuery = useScopeServicesQuery(selectedScope)
  const metaQuery = useSettingsMetaQuery()

  const serviceTabsPrefs: ServiceTabsPrefs = useMemo(
    () => parseServiceTabsPrefs(metaQuery.data?.settings?.service_tabs),
    [metaQuery.data?.settings?.service_tabs],
  )

  // Default: ALL − disconnected − error (− connecting). Sort by prefs.
  const allInstances = useMemo(
    () => filterAndSortScopeInstances(scopeServicesQuery.data || [], serviceTabsPrefs),
    [scopeServicesQuery.data, serviceTabsPrefs],
  )

  const selectedInstances = useMemo(() => {
    if (scopeKeys === null) return allInstances
    const keys = new Set(scopeKeys)
    return allInstances.filter((instance) => keys.has(scopeKeyOf(instance)))
  }, [allInstances, scopeKeys])

  useEffect(() => {
    setInstanceId("all")
  }, [allInstances, scopeKeys])

  useEffect(() => {
    if (
      instanceId !== "all" &&
      !selectedInstances.some((instance) => instance.instance_id === instanceId)
    ) {
      setInstanceId("all")
    }
  }, [instanceId, selectedInstances])

  const activeFilterCount = countActiveMcpRegistryFilters({ scopeKeys })

  return {
    activeFilterCount,
    agentIds,
    instanceId,
    query,
    scopeKeys,
    scopeInstances: selectedInstances,
    allInstances,
    scopeServicesQuery,
    selectedInstances,
    serviceTabsPrefs,
    setInstanceId,
    setQuery,
    setScopeKeys,
  }
}
