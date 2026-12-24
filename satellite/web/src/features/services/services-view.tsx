import { PlusIcon } from "lucide-react"
import { useEffect, useMemo, useState } from "react"

import { PageError, PageSkeleton } from "@/components/shared/page-states"
import { PanelCard } from "@/components/shared/panel-card"
import {
  WORKSPACE_LIST_INSET_CLASSNAME,
  WORKSPACE_TABS_CLASSNAME,
  WORKSPACE_TOOLBAR_CLASSNAME,
} from "@/components/shared/workspace-toolbar"
import { WorkspaceTabsList } from "@/components/shared/workspace-tabs-list"
import { breadcrumbUppercase, WorkspaceBreadcrumb } from "@/components/shared/workspace-page-header"
import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { FluidCardGrid } from "@/components/shared/fluid-card-grid"
import { ScrollPane } from "@/components/shared/scroll-pane"
import { UiverseSearchInput } from "@/components/shared/uiverse-search-input"
import { ServiceListCard } from "@/components/shared/service-list-card"
import { PaginationControls } from "@/components/shared/pagination-controls"
import { Button } from "@/components/ui/button"
import { Tabs, TabsContent, TabsTrigger } from "@/components/ui/tabs"
import { useScopesQuery } from "@/features/agents/queries"
import { useAgentScope } from "@/features/agents/use-agent-scope"
import { AddServiceDialog } from "@/features/services/add-service-dialog"
import {
  ServiceCardDialog,
  type ServiceCardAsideTab,
} from "@/features/services/service-card-dialog"
import type { HistoryPanelFilter } from "@/features/history/history-view"
import { ServicesFilterDialog } from "@/features/services/services-filter-dialog"
import { useServicesList } from "@/features/services/use-services-list"
import { usePagination, getPaginationInfo } from "@/hooks/use-pagination"
import type { AgentItem, ScopeSummary, ScopeView, ServiceInstance } from "@/lib/api"
import { useI18n } from "@/lib/i18n-context"

type ScopeCardId = "store" | string

function scopeIdFromSummary(summary: ScopeSummary): ScopeCardId {
  return summary.scope.type === "agent" ? summary.scope.agent_id : summary.scope.type
}

function scopeTitleFromSummary(summary: ScopeSummary, t: (key: string) => string): string {
  if (summary.scope.type === "all") return t("filterAll")
  if (summary.scope.type === "store") return t("store")
  if (summary.scope.type === "agent") return summary.scope.agent_id
  return scopeIdFromSummary(summary)
}

function selectedScopeFromId(scopeId: ScopeCardId): ScopeView {
  if (scopeId === "all") return { type: "all" }
  if (scopeId === "store") return { type: "store" }
  return { type: "agent", agent_id: scopeId }
}

export function ServicesView(props: {
  services: ServiceInstance[]
  agents: AgentItem[]
  busy: string | null
  error: string | null
  loading: boolean
  /** Open the service card on mount (e.g. from traces Detail → sessions). */
  openCardInstanceId?: string
  openCardTab?: "sessions"
  onOpenCardConsumed?: () => void
  onCheck: () => void
  onConnect: (service: ServiceInstance) => void
  onAdded: () => Promise<void>
  onDelete: (service: ServiceInstance) => void
  onDisconnect: (service: ServiceInstance) => void
  onOpen: (service: ServiceInstance) => void
  /** Jump to Traces → history pre-filtered (deep link from the usage pane). */
  onOpenHistory?: (filter: HistoryPanelFilter) => void
  onRefresh: () => void
  onRestart: (service: ServiceInstance) => void
}) {
  const { t } = useI18n()
  const [activeTab, setActiveTab] = useState<ScopeCardId>("all")
  const [selectedScopeId, setSelectedScopeId] = useState<ScopeCardId>("all")
  const [addOpen, setAddOpen] = useState(false)

  const scopesQuery = useScopesQuery()
  const scopes = scopesQuery.data || []

  const selectedScope = useMemo(() => selectedScopeFromId(selectedScopeId), [selectedScopeId])

  const {
    loadAgentScope,
    loadingScopeServices,
    scopeServices,
    scopeServicesError,
    scopeServicesErrorMessage,
  } = useAgentScope({ selectedScope, services: props.services })

  const { applySort, filteredServices, query, setQuery, setStatusFilter, statusFilter } =
    useServicesList(scopeServices)

  const statusFilterCount = statusFilter.length

  function selectScopeTab(scopeId: ScopeCardId) {
    setSelectedScopeId(scopeId)
    setActiveTab(scopeId)
  }

  function handleRefresh() {
    void props.onRefresh()
    void loadAgentScope()
  }

  const loadingScope = props.loading || loadingScopeServices
  const scopeTabContentClassName = "mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"

  const selectedScopeTitle = useMemo(() => {
    const summary = scopes.find((item) => scopeIdFromSummary(item) === selectedScopeId)
    if (summary) return scopeTitleFromSummary(summary, t)
    if (selectedScopeId === "all") return t("filterAll")
    if (selectedScopeId === "store") return t("store")
    return selectedScopeId
  }, [scopes, selectedScopeId, t])

  return (
    <>
      <WorkspaceBreadcrumb
        ariaLabel={t("breadcrumb")}
        crumbs={[
          {
            label: t("servicesWorkspaceTitle"),
            onClick: () => selectScopeTab("all"),
          },
          { label: breadcrumbUppercase(selectedScopeTitle) },
        ]}
        subtitle={t("servicesWorkspaceDescription", { count: scopeServices.length })}
      />

      <PanelCard className="h-full min-h-0 flex-1 gap-0 p-0">
        <Tabs
          value={activeTab}
          onValueChange={(value) => selectScopeTab(value)}
          className={WORKSPACE_TABS_CLASSNAME}
        >
          <div className={WORKSPACE_TOOLBAR_CLASSNAME}>
            <WorkspaceTabsList value={activeTab}>
              {scopes.map((summary) => {
                const scopeId = scopeIdFromSummary(summary)
                const title = scopeTitleFromSummary(summary, t)
                return (
                  <TabsTrigger key={scopeId} value={scopeId} title={title} className="flex-none">
                    {title}
                  </TabsTrigger>
                )
              })}
            </WorkspaceTabsList>
            <div className="ml-auto flex min-w-0 shrink-0 flex-wrap items-center justify-end gap-2">
              <UiverseSearchInput
                id="service-list-search"
                placeholder={t("searchServices")}
                value={query}
                onChange={setQuery}
              />
              <ServicesFilterDialog
                activeFilterCount={statusFilterCount}
                hideScopeFilters
                onSort={applySort}
                onStatusFilterChange={setStatusFilter}
                statusFilter={statusFilter}
              />
              <Button variant="outline" size="sm" onClick={handleRefresh} disabled={loadingScope}>
                <RefreshCwSpinIcon data-icon="inline-start" spinning={loadingScope} />
                {t("refresh")}
              </Button>
              <AddServiceDialog
                initialScope={selectedScope}
                onAdded={props.onAdded}
                open={addOpen}
                onOpenChange={setAddOpen}
                showTrigger={false}
                size="sm"
              />
            </div>
          </div>

          {scopes.map((summary) => {
            const scopeId = scopeIdFromSummary(summary)
            return (
              <TabsContent key={scopeId} value={scopeId} className={scopeTabContentClassName}>
                {activeTab === scopeId ? (
                  <ServicesScopeContent
                    busy={props.busy}
                    error={props.error}
                    filteredServices={filteredServices}
                    loading={loadingScope}
                    loadAgentScope={loadAgentScope}
                    onAdd={() => setAddOpen(true)}
                    onConnect={props.onConnect}
                    onDelete={props.onDelete}
                    onDisconnect={props.onDisconnect}
                    onOpen={props.onOpen}
                    onOpenCardConsumed={props.onOpenCardConsumed}
                    onOpenHistory={props.onOpenHistory}
                    onRefresh={handleRefresh}
                    onRestart={props.onRestart}
                    openCardInstanceId={props.openCardInstanceId}
                    openCardTab={props.openCardTab}
                    scopeError={scopeServicesError}
                    scopeErrorMessage={scopeServicesErrorMessage}
                    services={props.services}
                  />
                ) : null}
              </TabsContent>
            )
          })}
        </Tabs>
      </PanelCard>
    </>
  )
}

function AddServiceCard({ onSelect }: { onSelect: () => void }) {
  const { t } = useI18n()
  return (
    <div
      role="button"
      tabIndex={0}
      className="group flex min-h-[9.5rem] cursor-pointer flex-col items-center justify-center gap-2 rounded-lg border border-dashed border-border/70 bg-card/40 p-4 text-muted-foreground transition-colors hover:border-border hover:bg-muted/40 hover:text-foreground"
      onClick={onSelect}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault()
          onSelect()
        }
      }}
    >
      <span className="flex size-8 items-center justify-center rounded-md border border-dashed border-border/70">
        <PlusIcon className="size-4" />
      </span>
      <span className="text-sm font-medium">{t("addService")}</span>
    </div>
  )
}

function ServicesScopeContent({
  busy,
  error,
  filteredServices,
  loading,
  loadAgentScope,
  onAdd,
  onConnect,
  onDelete,
  onDisconnect,
  onOpen,
  onOpenCardConsumed,
  onOpenHistory,
  onRefresh,
  onRestart,
  openCardInstanceId,
  openCardTab,
  scopeError,
  scopeErrorMessage,
  services,
}: {
  busy: string | null
  error: string | null
  filteredServices: ServiceInstance[]
  loading: boolean
  loadAgentScope: () => void
  onAdd: () => void
  onConnect: (service: ServiceInstance) => void
  onDelete: (service: ServiceInstance) => void
  onDisconnect: (service: ServiceInstance) => void
  onOpen: (service: ServiceInstance) => void
  onOpenCardConsumed?: () => void
  onOpenHistory?: (filter: HistoryPanelFilter) => void
  onRefresh: () => void
  onRestart: (service: ServiceInstance) => void
  openCardInstanceId?: string
  openCardTab?: "sessions"
  scopeError: unknown
  scopeErrorMessage: string
  services: ServiceInstance[]
}) {
  const { t } = useI18n()
  const [cardServiceId, setCardServiceId] = useState<string | null>(null)
  const [cardTab, setCardTab] = useState<ServiceCardAsideTab>("preview")
  const pagination = usePagination(20)

  useEffect(() => {
    if (!openCardInstanceId) return
    setCardServiceId(openCardInstanceId)
    setCardTab(openCardTab ?? "sessions")
    onOpenCardConsumed?.()
  }, [openCardInstanceId, openCardTab, onOpenCardConsumed])

  const cardService =
    (cardServiceId
      ? filteredServices.find((service) => service.instance_id === cardServiceId) ||
        services.find((service) => service.instance_id === cardServiceId)
      : null) ?? null

  const paginatedServices = useMemo(() => {
    const start = pagination.offset
    const end = start + pagination.pageSize
    return filteredServices.slice(start, end)
  }, [filteredServices, pagination.offset, pagination.pageSize])

  const { from, to, pageCount } = getPaginationInfo(
    pagination.offset,
    paginatedServices.length,
    filteredServices.length,
    pagination.pageSize,
  )

  if (scopeError) {
    return (
      <PageError
        title={t("agentScopeFailedToLoad")}
        message={scopeErrorMessage}
        onRefresh={loadAgentScope}
      />
    )
  }

  if (error && services.length === 0) {
    return <PageError title={t("dashboardFailedToLoad")} message={error} onRefresh={onRefresh} />
  }

  if (loading && filteredServices.length === 0) {
    return <PageSkeleton />
  }

  return (
    <>
      <ScrollPane className="min-h-0 flex-1" innerClassName={WORKSPACE_LIST_INSET_CLASSNAME}>
        <FluidCardGrid>
          {paginatedServices.map((service) => (
            <ServiceListCard
              key={service.instance_id}
              service={service}
              onSelect={() => {
                setCardTab("preview")
                setCardServiceId(service.instance_id)
              }}
            />
          ))}
          <AddServiceCard onSelect={onAdd} />
        </FluidCardGrid>
      </ScrollPane>
      <PaginationControls
        from={from}
        to={to}
        total={filteredServices.length}
        pageSize={pagination.pageSize}
        pageSizes={pagination.pageSizes}
        page={pagination.page}
        pageCount={pageCount}
        onPageSizeChange={pagination.changePageSize}
        onPrevPage={pagination.prevPage}
        onNextPage={pagination.nextPage}
      />
      <ServiceCardDialog
        busy={busy}
        initialTab={cardTab}
        open={Boolean(cardService)}
        service={cardService}
        onOpenChange={(open) => {
          if (!open) {
            setCardServiceId(null)
            setCardTab("preview")
            onOpenCardConsumed?.()
          }
        }}
        onConnect={onConnect}
        onDelete={onDelete}
        onDisconnect={onDisconnect}
        onOpen={onOpen}
        onOpenHistory={onOpenHistory}
        onRestart={onRestart}
        onUpdated={async () => {
          await onRefresh()
        }}
      />
    </>
  )
}
