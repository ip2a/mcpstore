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

export function countActiveMcpRegistryFilters(filters: { scope: ScopeView }) {
  return filters.scope.type !== "all" ? 1 : 0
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
  const [selectedScope, setSelectedScope] = useState<ScopeView>({ type: "all" })
  const [instanceId, setInstanceId] = useState("all")
  const [query, setQuery] = useState("")
  const scopeServicesQuery = useScopeServicesQuery(selectedScope)
  const metaQuery = useSettingsMetaQuery()

  const serviceTabsPrefs: ServiceTabsPrefs = useMemo(
    () => parseServiceTabsPrefs(metaQuery.data?.settings?.service_tabs),
    [metaQuery.data?.settings?.service_tabs],
  )

  // Default: ALL − disconnected − error (− connecting). Sort by prefs.
  const scopeInstances = useMemo(
    () => filterAndSortScopeInstances(scopeServicesQuery.data || [], serviceTabsPrefs),
    [scopeServicesQuery.data, serviceTabsPrefs],
  )

  const selectedInstances =
    instanceId === "all"
      ? scopeInstances
      : scopeInstances.filter((instance) => instance.instance_id === instanceId)

  useEffect(() => {
    setInstanceId("all")
  }, [selectedScope])

  useEffect(() => {
    if (
      instanceId !== "all" &&
      !scopeInstances.some((instance) => instance.instance_id === instanceId)
    ) {
      setInstanceId("all")
    }
  }, [instanceId, scopeInstances])

  const activeFilterCount = countActiveMcpRegistryFilters({ scope: selectedScope })

  return {
    activeFilterCount,
    agentId: selectedScope.type === "agent" ? selectedScope.agent_id : "",
    agentIds,
    instanceId,
    query,
    selectedScope,
    scopeInstances,
    scopeServicesQuery,
    selectedInstances,
    serviceTabsPrefs,
    setInstanceId,
    setQuery,
    setSelectedScope,
  }
}
