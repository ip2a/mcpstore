import { useEffect, useMemo, useState } from "react"

import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { ToolListCard } from "@/components/shared/tool-list-card"
import { PageEmpty, PageError, PageSkeleton } from "@/components/shared/page-states"
import { PanelCard } from "@/components/shared/panel-card"
import {
  WORKSPACE_TABS_CLASSNAME,
  WORKSPACE_TOOLBAR_CLASSNAME,
} from "@/components/shared/workspace-toolbar"
import { WorkspaceTabsList } from "@/components/shared/workspace-tabs-list"
import { FluidCardGrid } from "@/components/shared/fluid-card-grid"
import { ScrollPane } from "@/components/shared/scroll-pane"
import { UiverseSearchInput } from "@/components/shared/uiverse-search-input"
import {
  breadcrumbUppercase,
  instanceScopeBreadcrumbLabel,
  WorkspaceBreadcrumb,
} from "@/components/shared/workspace-page-header"
import { Button } from "@/components/ui/button"
import { Tabs, TabsContent, TabsTrigger } from "@/components/ui/tabs"
import { useServiceTabsPrefsMutation } from "@/features/mcp-registry/use-service-tabs-prefs-mutation"
import { ToolsFilterDialog, type ToolSortBy } from "@/features/tools/tools-filter-dialog"
import { useToolsRegistry } from "@/features/tools/use-tools-registry"
import { useI18n } from "@/lib/i18n-context"
import type { AgentItem, ServiceInstance, ToolInfo } from "@/lib/api"
import { toolKey } from "@/lib/tool-info"

export function ToolsView(props: {
  agents: AgentItem[]
  services: ServiceInstance[]
  /** Select this service tab when arriving from tool-detail breadcrumb / deep link. */
  focusInstanceId?: string
  onFocusConsumed?: () => void
  onOpenTool: (instanceId: string, toolName: string) => void
}) {
  const { t } = useI18n()
  const [sortBy, setSortBy] = useState<ToolSortBy | null>(null)
  const { saveServiceTabsPrefs } = useServiceTabsPrefsMutation()
  const {
    activeFilterCount,
    agentId,
    agentIds,
    error,
    errorMessage,
    loadTools,
    loading,
    query,
    scope,
    instanceId,
    scopeInstances,
    serviceTabsPrefs,
    setAgentId,
    setQuery,
    setScope,
    setInstanceId,
    clearToolPolicy,
    setVisibilityFilter,
    visibilityFilter,
    visibleTools,
  } = useToolsRegistry({ agents: props.agents, services: props.services })

  // Breadcrumb / deep-link: switch scope filter then land on the service tab once.
  const focusInstanceId = props.focusInstanceId
  const onFocusConsumed = props.onFocusConsumed
  useEffect(() => {
    if (!focusInstanceId) return
    const focused = props.services.find((service) => service.instance_id === focusInstanceId)
    if (focused?.scope.type === "agent") {
      if (scope !== "agent" || agentId !== focused.scope.agent_id) {
        setScope("agent")
        setAgentId(focused.scope.agent_id)
        return
      }
    } else if (focused && scope !== "store") {
      setScope("store")
      return
    }
    if (!scopeInstances.some((instance) => instance.instance_id === focusInstanceId)) return
    if (instanceId !== focusInstanceId) setInstanceId(focusInstanceId)
    onFocusConsumed?.()
  }, [
    agentId,
    focusInstanceId,
    instanceId,
    onFocusConsumed,
    props.services,
    scope,
    scopeInstances,
    setAgentId,
    setInstanceId,
    setScope,
  ])

  const sortedTools = useMemo(() => {
    const items = [...visibleTools]
    if (sortBy === "name") {
      items.sort((a, b) => a.tool.name.localeCompare(b.tool.name))
    } else if (sortBy === "service") {
      items.sort((a, b) => {
        const byService = a.instance.service_name.localeCompare(b.instance.service_name)
        return byService !== 0 ? byService : a.tool.name.localeCompare(b.tool.name)
      })
    }
    return items
  }, [sortBy, visibleTools])

  const serviceTabs = useMemo(
    () => [
      { id: "all", label: t("filterAll") },
      ...scopeInstances.map((instance) => ({
        id: instance.instance_id,
        label: instance.service_name,
      })),
    ],
    [scopeInstances, t],
  )

  const selectedInstance = scopeInstances.find((instance) => instance.instance_id === instanceId)
  const serviceTabLabel = breadcrumbUppercase(
    selectedInstance?.service_name ||
      serviceTabs.find((tab) => tab.id === instanceId)?.label ||
      t("filterAll"),
  )
  const isAllServices = instanceId === "all"
  const listCrumbs = isAllServices
    ? [
        { label: t("navTools"), onClick: () => setInstanceId("all") },
        { label: breadcrumbUppercase(t("filterAll")) },
      ]
    : [
        { label: t("navTools"), onClick: () => setInstanceId("all") },
        {
          label: selectedInstance
            ? instanceScopeBreadcrumbLabel(selectedInstance.scope, {
                store: t("store"),
                all: t("filterAll"),
              })
            : breadcrumbUppercase(scope === "agent" ? agentId || t("agent") : t("store")),
          onClick: () => setInstanceId("all"),
        },
        { label: serviceTabLabel },
      ]

  const tabContentClassName = "mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"

  return (
    <>
      <WorkspaceBreadcrumb
        ariaLabel={t("breadcrumb")}
        crumbs={listCrumbs}
        subtitle={t("toolRegistryDescription", {
          count: visibleTools.length,
          scope:
            scope === "agent" ? t("agentScopeLabel", { agentId: agentId || "-" }) : t("storeScope"),
        })}
      />

      <PanelCard className="h-full min-h-0 flex-1 gap-0 p-0">
        <Tabs value={instanceId} onValueChange={setInstanceId} className={WORKSPACE_TABS_CLASSNAME}>
          <div className={WORKSPACE_TOOLBAR_CLASSNAME}>
            <WorkspaceTabsList value={instanceId}>
              {serviceTabs.map((tab) => (
                <TabsTrigger key={tab.id} value={tab.id} title={tab.label} className="flex-none">
                  {tab.label}
                </TabsTrigger>
              ))}
            </WorkspaceTabsList>
            <div className="ml-auto flex min-w-0 shrink-0 flex-wrap items-center justify-end gap-2">
              <UiverseSearchInput
                id="tool-list-search"
                placeholder={t("searchTools")}
                value={query}
                onChange={setQuery}
              />
              <ToolsFilterDialog
                activeFilterCount={activeFilterCount}
                agentId={agentId}
                agentIds={agentIds}
                hideServiceFilter
                instanceId={instanceId}
                onAgentIdChange={setAgentId}
                onClearPolicy={
                  instanceId !== "all"
                    ? () => {
                        const instance = scopeInstances.find(
                          (item) => item.instance_id === instanceId,
                        )
                        if (instance) void clearToolPolicy(instance)
                      }
                    : undefined
                }
                onInstanceIdChange={setInstanceId}
                onScopeChange={setScope}
                onServiceTabsPrefsChange={(prefs) => void saveServiceTabsPrefs(prefs)}
                onSort={setSortBy}
                onVisibilityFilterChange={setVisibilityFilter}
                scope={scope}
                scopeInstances={scopeInstances}
                serviceTabsPrefs={serviceTabsPrefs}
                sortBy={sortBy}
                visibilityFilter={visibilityFilter}
              />
              <Button size="sm" variant="outline" onClick={loadTools} disabled={loading}>
                <RefreshCwSpinIcon data-icon="inline-start" spinning={loading} />
                {t("refresh")}
              </Button>
            </div>
          </div>

          {serviceTabs.map((tab) => (
            <TabsContent key={tab.id} value={tab.id} className={tabContentClassName}>
              {instanceId === tab.id ? (
                <ToolsTabContent
                  error={error}
                  errorMessage={errorMessage}
                  loading={loading}
                  loadTools={loadTools}
                  onOpenTool={props.onOpenTool}
                  tools={sortedTools}
                />
              ) : null}
            </TabsContent>
          ))}
        </Tabs>
      </PanelCard>
    </>
  )
}

function ToolsTabContent({
  error,
  errorMessage,
  loadTools,
  loading,
  onOpenTool,
  tools,
}: {
  error: unknown
  errorMessage: string
  loadTools: () => void
  loading: boolean
  onOpenTool: (instanceId: string, toolName: string) => void
  tools: Array<{ instance: ServiceInstance; tool: ToolInfo }>
}) {
  const { t } = useI18n()

  if (error) {
    return (
      <div className="px-4 py-2">
        <PageError title={t("toolsFailedToLoad")} message={errorMessage} onRefresh={loadTools} />
      </div>
    )
  }

  if (loading && !tools.length) {
    return (
      <div className="px-4 py-2">
        <PageSkeleton />
      </div>
    )
  }

  if (!tools.length) {
    return (
      <div className="px-4 py-2">
        <PageEmpty
          title={t("noTools")}
          description={t("noToolsScopeDescription")}
          onRefresh={loadTools}
        />
      </div>
    )
  }

  return (
    <ScrollPane className="min-h-0 flex-1" innerClassName="px-4 py-2">
      <FluidCardGrid>
        {tools.map(({ instance, tool }) => {
          const key = toolKey(instance.instance_id, tool)
          return (
            <ToolListCard
              key={key}
              instance={instance}
              tool={tool}
              onSelect={() => onOpenTool(instance.instance_id, tool.name)}
            />
          )
        })}
      </FluidCardGrid>
    </ScrollPane>
  )
}
