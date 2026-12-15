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
import { PaginationControls } from "@/components/shared/pagination-controls"
import { useServiceTabsPrefsMutation } from "@/features/mcp-registry/use-service-tabs-prefs-mutation"
import { ToolsFilterDialog, type ToolSortBy } from "@/features/tools/tools-filter-dialog"
import { useToolsRegistry } from "@/features/tools/use-tools-registry"
import { usePagedList } from "@/hooks/use-pagination"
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
    agentIds,
    allInstances,
    scopedInstances,
    error,
    errorMessage,
    loadTools,
    loading,
    query,
    scopeKeys,
    instanceId,
    scopeInstances,
    serviceTabsPrefs,
    setQuery,
    setScopeKeys,
    setInstanceId,
    clearToolPolicy,
    setVisibilityFilter,
    visibilityFilter,
    visibleTools,
  } = useToolsRegistry({ agents: props.agents, services: props.services })

  // Breadcrumb / deep-link: land on the service tab once it is visible.
  const focusInstanceId = props.focusInstanceId
  const onFocusConsumed = props.onFocusConsumed
  useEffect(() => {
    if (!focusInstanceId) return
    if (!scopeInstances.some((instance) => instance.instance_id === focusInstanceId)) {
      if (loading || !allInstances.some((instance) => instance.instance_id === focusInstanceId))
        return
      if (!scopedInstances.some((instance) => instance.instance_id === focusInstanceId)) {
        setScopeKeys(null)
      } else if (visibilityFilter !== "all") {
        setVisibilityFilter("all")
      }
      return
    }
    if (instanceId !== focusInstanceId) setInstanceId(focusInstanceId)
    onFocusConsumed?.()
  }, [
    focusInstanceId,
    instanceId,
    onFocusConsumed,
    scopeInstances,
    loading,
    allInstances,
    scopedInstances,
    visibilityFilter,
    setVisibilityFilter,
    setInstanceId,
    setScopeKeys,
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
  const scopeLabel =
    scopeKeys === null
      ? t("filterAll")
      : scopeKeys.length === 0
        ? "0"
        : scopeKeys
            .map((key) => (key === "store" ? t("store") : `${t("agent")} · ${key.slice(6)}`))
            .join(", ")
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
            : breadcrumbUppercase(scopeLabel),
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
        subtitle={t("toolRegistryDescription")}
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
                agentIds={agentIds}
                hideServiceFilter
                instanceId={instanceId}
                noun={t("navTools")}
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
                onScopeKeysChange={setScopeKeys}
                onServiceTabsPrefsChange={(prefs) => void saveServiceTabsPrefs(prefs)}
                onSort={setSortBy}
                onVisibilityFilterChange={setVisibilityFilter}
                scopeKeys={scopeKeys}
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
                  resetKeys={[query, sortBy, scopeKeys, visibilityFilter]}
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
  resetKeys,
  tools,
}: {
  error: unknown
  errorMessage: string
  loadTools: () => void
  loading: boolean
  onOpenTool: (instanceId: string, toolName: string) => void
  resetKeys: readonly unknown[]
  tools: Array<{ instance: ServiceInstance; tool: ToolInfo }>
}) {
  const { t } = useI18n()
  const { pageItems, pager } = usePagedList(tools, resetKeys)

  if (error) {
    return <PageError title={t("toolsFailedToLoad")} message={errorMessage} onRefresh={loadTools} />
  }

  if (loading && !tools.length) {
    return <PageSkeleton />
  }

  if (!tools.length) {
    return <PageEmpty title={t("noToolsFound")} />
  }

  return (
    <>
      <ScrollPane className="min-h-0 flex-1" innerClassName="px-4 py-2">
        <FluidCardGrid>
          {pageItems.map(({ instance, tool }) => {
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
      <PaginationControls {...pager} />
    </>
  )
}
