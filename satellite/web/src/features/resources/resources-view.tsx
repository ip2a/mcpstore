import { useMemo, useState } from "react"

import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { ResourceListCard } from "@/components/shared/resource-list-card"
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
import {
  McpRegistryFilterDialog,
  type RegistrySortBy,
} from "@/features/mcp-registry/mcp-registry-filter-dialog"
import { useServiceTabsPrefsMutation } from "@/features/mcp-registry/use-service-tabs-prefs-mutation"
import { useResourcesRegistry } from "@/features/resources/use-resources-registry"
import { usePagedList } from "@/hooks/use-pagination"
import { useI18n } from "@/lib/i18n-context"
import type { AgentItem, ResourceInfo, ServiceInstance } from "@/lib/api"

export function ResourcesView(props: {
  agents: AgentItem[]
  services: ServiceInstance[]
  onOpenResource: (instanceId: string, resourceUri: string) => void
}) {
  const { t } = useI18n()
  const [sortBy, setSortBy] = useState<RegistrySortBy | null>(null)
  const { saveServiceTabsPrefs } = useServiceTabsPrefsMutation()
  const {
    activeFilterCount,
    agentIds,
    error,
    errorMessage,
    instanceId,
    loadResources,
    loading,
    query,
    scopeInstances,
    scopeKeys,
    serviceTabsPrefs,
    setInstanceId,
    setQuery,
    setScopeKeys,
    visibleResources,
  } = useResourcesRegistry({ agents: props.agents, services: props.services })

  const sortedResources = useMemo(() => {
    const items = [...visibleResources]
    if (sortBy === "name") {
      items.sort((a, b) => a.resource.name.localeCompare(b.resource.name))
    } else if (sortBy === "service") {
      items.sort((a, b) => {
        const byService = a.instance.service_name.localeCompare(b.instance.service_name)
        return byService !== 0 ? byService : a.resource.name.localeCompare(b.resource.name)
      })
    }
    return items
  }, [sortBy, visibleResources])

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
      ? t("allScopes")
      : scopeKeys.length === 0
        ? "—"
        : scopeKeys
            .map((key) => (key === "store" ? t("store") : `${t("agent")} · ${key.slice(6)}`))
            .join(", ")
  const isAllServices = instanceId === "all"
  const listCrumbs = isAllServices
    ? [
        { label: t("navResources"), onClick: () => setInstanceId("all") },
        { label: breadcrumbUppercase(t("filterAll")) },
      ]
    : [
        { label: t("navResources"), onClick: () => setInstanceId("all") },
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
        subtitle={t("resourceRegistryDescription")}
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
                id="resource-list-search"
                placeholder={t("searchResources")}
                value={query}
                onChange={setQuery}
              />
              <McpRegistryFilterDialog
                activeFilterCount={activeFilterCount}
                agentIds={agentIds}
                hideServiceFilter
                instanceId={instanceId}
                noun={t("navResources")}
                onInstanceIdChange={setInstanceId}
                onScopeKeysChange={setScopeKeys}
                onServiceTabsPrefsChange={(prefs) => void saveServiceTabsPrefs(prefs)}
                onSort={setSortBy}
                scopeInstances={scopeInstances}
                scopeKeys={scopeKeys}
                serviceTabsPrefs={serviceTabsPrefs}
                sortBy={sortBy}
              />
              <Button size="sm" variant="outline" onClick={loadResources} disabled={loading}>
                <RefreshCwSpinIcon data-icon="inline-start" spinning={loading} />
                {t("refresh")}
              </Button>
            </div>
          </div>

          {serviceTabs.map((tab) => (
            <TabsContent key={tab.id} value={tab.id} className={tabContentClassName}>
              {instanceId === tab.id ? (
                <ResourcesTabContent
                  error={error}
                  errorMessage={errorMessage}
                  loading={loading}
                  loadResources={loadResources}
                  onOpenResource={props.onOpenResource}
                  resetKeys={[query, sortBy, scopeKeys]}
                  resources={sortedResources}
                />
              ) : null}
            </TabsContent>
          ))}
        </Tabs>
      </PanelCard>
    </>
  )
}

function ResourcesTabContent({
  error,
  errorMessage,
  loadResources,
  loading,
  onOpenResource,
  resetKeys,
  resources,
}: {
  error: unknown
  errorMessage: string
  loadResources: () => void
  loading: boolean
  onOpenResource: (instanceId: string, resourceUri: string) => void
  resetKeys: readonly unknown[]
  resources: Array<{ instance: ServiceInstance; resource: ResourceInfo }>
}) {
  const { t } = useI18n()
  const { pageItems, pager } = usePagedList(resources, resetKeys)

  if (error) {
    return (
      <PageError
        title={t("resourcesFailedToLoad")}
        message={errorMessage}
        onRefresh={loadResources}
      />
    )
  }

  if (loading && !resources.length) {
    return <PageSkeleton />
  }

  if (!resources.length) {
    return <PageEmpty title={t("noResourcesFound")} />
  }

  return (
    <>
      <ScrollPane className="min-h-0 flex-1" innerClassName="px-4 py-2">
        <FluidCardGrid>
          {pageItems.map(({ instance, resource }) => (
            <ResourceListCard
              key={`${instance.instance_id}:${resource.uri}`}
              instance={instance}
              resource={resource}
              onSelect={() => onOpenResource(instance.instance_id, resource.uri)}
            />
          ))}
        </FluidCardGrid>
      </ScrollPane>
      <PaginationControls {...pager} />
    </>
  )
}
