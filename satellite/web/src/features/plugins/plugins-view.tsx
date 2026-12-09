import { useEffect, useMemo, useState } from "react"
import { useQueryClient } from "@tanstack/react-query"

import { UiverseSearchInput } from "@/components/shared/uiverse-search-input"
import { PageEmpty, PageError, PageSkeleton } from "@/components/shared/page-states"
import { PanelCard } from "@/components/shared/panel-card"
import {
  WORKSPACE_LIST_INSET_CLASSNAME,
  WORKSPACE_TABS_CLASSNAME,
  WORKSPACE_TOOLBAR_CLASSNAME,
} from "@/components/shared/workspace-toolbar"
import { WorkspaceTabsList } from "@/components/shared/workspace-tabs-list"
import { PluginListCard, type PluginItem } from "@/components/shared/plugin-list-card"
import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { FluidCardGrid } from "@/components/shared/fluid-card-grid"
import { ScrollPane } from "@/components/shared/scroll-pane"
import { WorkspacePageHeader } from "@/components/shared/workspace-page-header"
import { PaginationControls } from "@/components/shared/pagination-controls"
import { Button } from "@/components/ui/button"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { TriangleAlertIcon } from "lucide-react"
import { Tabs, TabsContent, TabsTrigger } from "@/components/ui/tabs"
import {
  useClientPluginMarketQuery,
  useClientPluginsQuery,
  usePluginAction,
  usePluginCatalogRefresh,
  usePluginUpdate,
  isMarketUnreachableError,
} from "@/features/clients/client-plugins-panel"
import { AgentPluginDetailDialog } from "@/features/plugins/agent-plugin-detail-dialog"
import { AgentsFilterDialog } from "@/features/plugins/agents-filter-dialog"
import { ServicesMarketTab } from "@/features/plugins/services-market-tab"
import { usePagination, getPaginationInfo } from "@/hooks/use-pagination"
import { useStickyListOrder } from "@/hooks/use-sticky-list-order"
import { queryKeys } from "@/lib/query-keys"
import { useI18n } from "@/lib/i18n-context"

type PluginTab = "services" | "agents"

/** Weight: installed > detected > title. Installed-not-detected beats detected-not-installed. */
function comparePluginsInstalledFirst(a: PluginItem, b: PluginItem): number {
  if (a.installed !== b.installed) return a.installed ? -1 : 1
  const aDetected = Boolean(a.detect)
  const bDetected = Boolean(b.detect)
  if (aDetected !== bDetected) return aDetected ? -1 : 1
  return a.title.localeCompare(b.title, undefined, { sensitivity: "base" })
}

export function PluginsView({ initialTab }: { initialTab?: PluginTab } = {}) {
  const { t } = useI18n()
  const queryClient = useQueryClient()
  const [tab, setTab] = useState<PluginTab>(initialTab ?? "agents")
  const [query, setQuery] = useState("")
  const [installedOnly, setInstalledOnly] = useState(false)
  const [selectedPluginId, setSelectedPluginId] = useState<string | null>(null)
  const pluginAction = usePluginAction()
  const pluginUpdate = usePluginUpdate()
  const catalogRefresh = usePluginCatalogRefresh()
  const pagination = usePagination(20)

  useEffect(() => {
    if (initialTab) setTab(initialTab)
  }, [initialTab])

  useEffect(() => {
    pagination.resetPage()
  }, [tab, query, installedOnly])

  const marketQuery = useClientPluginMarketQuery()
  const pluginsQuery = useClientPluginsQuery()
  const pluginBusy = pluginAction.isPending || pluginUpdate.isPending
  const refreshing = catalogRefresh.isPending || marketQuery.isFetching || pluginsQuery.isFetching

  const tabs = useMemo(
    () => [
      { id: "services" as const, label: t("services") },
      { id: "agents" as const, label: t("agents") },
    ],
    [t],
  )

  const agentPlugins = useMemo<PluginItem[]>(() => {
    const installedById = new Map(
      (pluginsQuery.data?.plugins ?? []).map((plugin) => [plugin.id, plugin]),
    )
    const catalogFetchedAt =
      marketQuery.data?.catalog_fetched_at ?? pluginsQuery.data?.catalog_fetched_at
    const lastDetect = pluginsQuery.data?.last_detect ?? null
    return (marketQuery.data?.plugins ?? []).map((entry) => {
      const installed = installedById.get(entry.id)
      const installedVersion = installed?.plugin_version || entry.installed || null
      return {
        id: entry.id,
        name: entry.id,
        title: entry.label,
        description: entry.description?.trim() || "",
        version: installedVersion || entry.plugin_version,
        author: "mcpstore",
        installed: Boolean(entry.installed || installed),
        kind: "agent" as const,
        updateAvailable: entry.update_available,
        detect: entry.detect,
        discoverPath: entry.discover_path,
        icon: entry.icon,
        iconUrl: entry.icon_url,
        marketVersion: entry.plugin_version,
        installedVersion,
        enabled: installed?.enabled ?? null,
        error: installed?.error ?? null,
        specVersion: installed?.spec_version ?? null,
        catalogFetchedAt: catalogFetchedAt ?? null,
        lastDetect,
      }
    })
  }, [marketQuery.data, pluginsQuery.data])

  const selectedPlugin = useMemo(
    () => (selectedPluginId ? agentPlugins.find((plugin) => plugin.id === selectedPluginId) : null),
    [agentPlugins, selectedPluginId],
  )

  // Installed first on enter; install/uninstall keeps position until tab re-enter.
  const orderedAgentPlugins = useStickyListOrder(
    agentPlugins,
    (plugin) => plugin.id,
    comparePluginsInstalledFirst,
    tab,
  )

  const visiblePlugins = useMemo(() => {
    const normalized = query.trim().toLowerCase()
    return orderedAgentPlugins.filter((plugin) => {
      if (installedOnly && !plugin.installed) return false
      if (!normalized) return true
      return (
        plugin.name.toLowerCase().includes(normalized) ||
        plugin.title.toLowerCase().includes(normalized) ||
        plugin.description.toLowerCase().includes(normalized) ||
        plugin.author.toLowerCase().includes(normalized)
      )
    })
  }, [orderedAgentPlugins, query, installedOnly])

  const paginatedPlugins = useMemo(() => {
    const start = pagination.offset
    const end = start + pagination.pageSize
    return visiblePlugins.slice(start, end)
  }, [visiblePlugins, pagination.offset, pagination.pageSize])

  const { from, to, pageCount } = getPaginationInfo(
    pagination.offset,
    paginatedPlugins.length,
    visiblePlugins.length,
    pagination.pageSize,
  )

  const agentsLoading =
    (marketQuery.isPending && !marketQuery.data) || (pluginsQuery.isPending && !pluginsQuery.data)
  const marketUnreachable = Boolean(
    marketQuery.isError && isMarketUnreachableError(marketQuery.error),
  )
  const agentsErrored =
    pluginsQuery.isError ||
    (marketQuery.isError && !marketUnreachable) ||
    (!marketQuery.data && marketQuery.isError)

  // The agents tab refreshes the catalog itself (the only fetcher); the
  // services tab just refetches. The featured key is a prefix of every
  // registry page key: one invalidation covers both.
  const refresh = () => {
    if (tab === "agents") {
      catalogRefresh.mutate()
      return
    }
    void queryClient.invalidateQueries({ queryKey: queryKeys.servicesMarketFeatured })
    void queryClient.invalidateQueries({ queryKey: queryKeys.scopeServices({ type: "store" }) })
  }

  const tabContentClassName = "mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"

  return (
    <>
      <WorkspacePageHeader
        title={<h1 className="text-lg font-semibold">{t("pluginRegistryTitle")}</h1>}
        subtitle={t("pluginRegistryDescription", {
          count: tab === "agents" ? visiblePlugins.length : agentPlugins.length,
        })}
      />

      <PanelCard className="h-full min-h-0 flex-1 gap-0 p-0">
        <Tabs
          value={tab}
          onValueChange={(value) => setTab(value as PluginTab)}
          className={WORKSPACE_TABS_CLASSNAME}
        >
          <div className={WORKSPACE_TOOLBAR_CLASSNAME}>
            <WorkspaceTabsList value={tab}>
              {tabs.map((item) => (
                <TabsTrigger key={item.id} value={item.id} title={item.label} className="flex-none">
                  {item.label}
                </TabsTrigger>
              ))}
            </WorkspaceTabsList>
            <div className="ml-auto flex min-w-0 shrink-0 flex-wrap items-center justify-end gap-2">
              <UiverseSearchInput
                id="plugin-list-search"
                placeholder={t("searchPlugins")}
                value={query}
                onChange={setQuery}
              />
              {tab === "agents" ? (
                <AgentsFilterDialog
                  installedOnly={installedOnly}
                  onInstalledOnlyChange={setInstalledOnly}
                />
              ) : null}
              <Button size="sm" variant="outline" onClick={refresh} disabled={refreshing}>
                <RefreshCwSpinIcon data-icon="inline-start" spinning={refreshing} />
                {t("refresh")}
              </Button>
            </div>
          </div>

          <TabsContent value="services" className={tabContentClassName}>
            {tab !== "services" ? null : <ServicesMarketTab query={query} />}
          </TabsContent>

          <TabsContent value="agents" className={tabContentClassName}>
            {tab !== "agents" ? null : agentsErrored ? (
              <PageError onRefresh={refresh} />
            ) : agentsLoading ? (
              <PageSkeleton />
            ) : tab === "agents" && marketUnreachable ? (
              <>
                <div className={WORKSPACE_LIST_INSET_CLASSNAME}>
                  <Alert className="border-amber-500/40 bg-amber-500/10 text-amber-700 dark:text-amber-400">
                    <TriangleAlertIcon />
                    <AlertTitle>{t("clientPluginMarketUnreachable")}</AlertTitle>
                    <AlertDescription>{t("clientPluginMarketUnreachableHint")}</AlertDescription>
                  </Alert>
                </div>
                {visiblePlugins.length ? (
                  <>
                    <ScrollPane
                      className="min-h-0 flex-1"
                      innerClassName={WORKSPACE_LIST_INSET_CLASSNAME}
                    >
                      <FluidCardGrid>
                        {paginatedPlugins.map((plugin) => (
                          <PluginListCard
                            key={`${plugin.kind}:${plugin.id}`}
                            busy={pluginBusy}
                            plugin={plugin}
                            onOpen={(item) => setSelectedPluginId(item.id)}
                            onInstall={(id) => pluginAction.mutate({ action: "install", id })}
                            onUpdate={(id) => pluginUpdate.mutate(id)}
                          />
                        ))}
                      </FluidCardGrid>
                    </ScrollPane>
                    <PaginationControls
                      from={from}
                      to={to}
                      total={visiblePlugins.length}
                      pageSize={pagination.pageSize}
                      pageSizes={pagination.pageSizes}
                      page={pagination.page}
                      pageCount={pageCount}
                      onPageSizeChange={pagination.changePageSize}
                      onPrevPage={pagination.prevPage}
                      onNextPage={pagination.nextPage}
                    />
                  </>
                ) : (
                  <div className={WORKSPACE_LIST_INSET_CLASSNAME}>
                    <PageEmpty
                      title={t("noPlugins")}
                      description={t("noPluginsDescription")}
                      onRefresh={refresh}
                    />
                  </div>
                )}
              </>
            ) : visiblePlugins.length ? (
              <>
                <ScrollPane
                  className="min-h-0 flex-1"
                  innerClassName={WORKSPACE_LIST_INSET_CLASSNAME}
                >
                  <FluidCardGrid>
                    {paginatedPlugins.map((plugin) => (
                      <PluginListCard
                        key={`${plugin.kind}:${plugin.id}`}
                        busy={pluginBusy}
                        plugin={plugin}
                        onOpen={(item) => setSelectedPluginId(item.id)}
                        onInstall={(id) => pluginAction.mutate({ action: "install", id })}
                        onUpdate={(id) => pluginUpdate.mutate(id)}
                      />
                    ))}
                  </FluidCardGrid>
                </ScrollPane>
                <PaginationControls
                  from={from}
                  to={to}
                  total={visiblePlugins.length}
                  pageSize={pagination.pageSize}
                  pageSizes={pagination.pageSizes}
                  page={pagination.page}
                  pageCount={pageCount}
                  onPageSizeChange={pagination.changePageSize}
                  onPrevPage={pagination.prevPage}
                  onNextPage={pagination.nextPage}
                />
              </>
            ) : (
              <div className={WORKSPACE_LIST_INSET_CLASSNAME}>
                <PageEmpty
                  title={t("noPlugins")}
                  description={t("noPluginsDescription")}
                  onRefresh={refresh}
                />
              </div>
            )}
          </TabsContent>
        </Tabs>
      </PanelCard>

      {selectedPlugin ? (
        <AgentPluginDetailDialog
          busy={pluginBusy}
          plugin={selectedPlugin}
          onClose={() => setSelectedPluginId(null)}
          onInstall={(id) => pluginAction.mutate({ action: "install", id })}
          onUpdate={(id) => pluginUpdate.mutate(id)}
        />
      ) : null}
    </>
  )
}
