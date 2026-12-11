import { useState, useMemo } from "react"
import { useQueryClient } from "@tanstack/react-query"
import {
  AlertCircleIcon,
  ChevronRightIcon,
  CircleCheckBigIcon,
  LockKeyholeIcon,
  Loader2Icon,
  PlusIcon,
} from "lucide-react"
import { toast } from "sonner"

import { AgentIdPicker } from "@/components/shared/agent-id-picker"
import { DIALOG_COMPACT_SIZE } from "@/components/shared/dialog-size"
import { UiverseSearchInput } from "@/components/shared/uiverse-search-input"
import { PageEmpty, PageError, PageSkeleton } from "@/components/shared/page-states"
import { PanelCard } from "@/components/shared/panel-card"
import { SERVICE_STATUS_LABEL_KEYS } from "@/components/shared/service-status-badge"
import {
  WORKSPACE_LIST_INSET_CLASSNAME,
  WORKSPACE_TOOLBAR_CLASSNAME,
} from "@/components/shared/workspace-toolbar"
import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { FluidCardGrid } from "@/components/shared/fluid-card-grid"
import { ScrollPane } from "@/components/shared/scroll-pane"
import {
  breadcrumbUppercase,
  WorkspaceBreadcrumb,
  WorkspacePageHeader,
} from "@/components/shared/workspace-page-header"
import { Button } from "@/components/ui/button"
import { CodeBlockCopyButton } from "@/components/ui/code-block"
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Field, FieldLabel } from "@/components/ui/field"
import { Spinner } from "@/components/ui/spinner"
import { useScopeServicesQuery, useScopesQuery } from "@/features/agents/queries"
import { getAgentId } from "@/features/agents/model"
import { McpfsScopeEntryRow } from "@/features/mcpfs/mcpfs-scope-detail"
import { useGatewayStatusQuery, useWiredClientsQuery } from "@/features/clients/queries"
import {
  SettingsCardAddRow,
  SettingsRow,
  SettingsSection,
} from "@/features/settings/settings-section"
import { AddServiceDialog } from "@/features/services/add-service-dialog"
import {
  deriveServiceDisplayStatus,
  type ServiceDisplayStatus,
} from "@/features/services/service-display-status"
import { ServicesFilterDialog } from "@/features/services/services-filter-dialog"
import { serviceListLiveQueryOptions } from "@/features/services/service-live-query"
import {
  createAgentShell,
  type AgentItem,
  type GatewayStatus,
  type ScopeSummary,
  type ScopeView as ApiScopeView,
  type ServiceInstance,
  type WiredEntry,
} from "@/lib/api"
import { getServiceEndpointLabel, getServiceTransport } from "@/lib/service-info"
import { queryKeys } from "@/lib/query-keys"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

/** Store → `/mcp`; agent → `/mcp/{id}` (prefer wired URL when present). */
function scopeMcpUrl(
  scope: ApiScopeView,
  status: GatewayStatus | undefined,
  wired: WiredEntry[] | undefined,
): string | null {
  if (!status?.url) return null
  if (scope.type !== "agent") return status.url
  const entry = wired?.find((item) => item.client_id === scope.agent_id)
  if (entry?.url) return entry.url
  return `${status.url.replace(/\/$/, "")}/${scope.agent_id}`
}

const SCOPE_STATUS_ORDER: ServiceDisplayStatus[] = [
  "connected",
  "disconnected",
  "auth_required",
  "error",
  "connecting",
]

const SCOPE_STATUS_COLOR: Record<ServiceDisplayStatus, string> = {
  connected: "text-emerald-500",
  connecting: "text-amber-500",
  disconnected: "text-muted-foreground",
  auth_required: "text-amber-500",
  error: "text-destructive",
}

function scopeIdFromSummary(summary: ScopeSummary): string {
  return summary.scope.type === "agent" ? summary.scope.agent_id : summary.scope.type
}

function scopeTitleFromSummary(summary: ScopeSummary, t: (key: string) => string): string {
  if (summary.scope.type === "all") return "all"
  if (summary.scope.type === "store") return t("store")
  if (summary.scope.type === "agent") return summary.scope.agent_id
  return scopeIdFromSummary(summary)
}

function scopeViewFromId(scopeId: string): ApiScopeView {
  if (scopeId === "all") return { type: "all" }
  if (scopeId === "store") return { type: "store" }
  return { type: "agent", agent_id: scopeId }
}

function servicesForScope(services: ServiceInstance[], scope: ApiScopeView): ServiceInstance[] {
  if (scope.type === "store") {
    return services.filter((service) => service.scope.type === "store")
  }
  if (scope.type === "agent") {
    return services.filter(
      (service) => service.scope.type === "agent" && service.scope.agent_id === scope.agent_id,
    )
  }
  return services
}

export function ScopeView(props: {
  onAddedAndConnecting?: (instanceId: string) => Promise<void>
  agents?: AgentItem[]
  scopeId?: string
  onScopeIdChange?: (scopeId: string | null) => void
  onOpenService?: (service: ServiceInstance) => void
  onOpenMcpfs?: (scopeId: string) => void
}) {
  const { t } = useI18n()
  const client = useQueryClient()
  const scopesQuery = useScopesQuery()
  const scopes = useMemo(
    () => (scopesQuery.data || []).filter((summary) => summary.scope.type !== "all"),
    [scopesQuery.data],
  )
  const [localScopeId, setLocalScopeId] = useState<string | null>(props.scopeId ?? null)
  const selectedScopeId = props.onScopeIdChange ? (props.scopeId ?? null) : localScopeId
  const setSelectedScopeId = props.onScopeIdChange ?? setLocalScopeId
  const [searchQuery, setSearchQuery] = useState("")
  const [statusFilter, setStatusFilter] = useState<ServiceDisplayStatus[]>([])
  const [addScopeOpen, setAddScopeOpen] = useState(false)
  const [addServiceOpen, setAddServiceOpen] = useState(false)
  const existingAgentIds = useMemo(
    () => [
      ...new Set([
        ...(props.agents || []).map(getAgentId).filter(Boolean),
        ...scopes
          .filter((summary) => summary.scope.type === "agent")
          .map((summary) => (summary.scope.type === "agent" ? summary.scope.agent_id : ""))
          .filter(Boolean),
      ]),
    ],
    [props.agents, scopes],
  )

  const selectedScope: ApiScopeView | null = useMemo(
    () => (selectedScopeId ? scopeViewFromId(selectedScopeId) : null),
    [selectedScopeId],
  )

  // Overview cards + drilled-in list share the same live policy: poll only while
  // connecting/disconnecting; otherwise one fetch on mount/refresh.
  const liveServicesQuery = useScopeServicesQuery(selectedScope ?? { type: "all" }, {
    enabled:
      selectedScope == null || selectedScope.type !== "agent" || Boolean(selectedScope.agent_id),
    ...serviceListLiveQueryOptions,
  })

  const liveServices = liveServicesQuery.data || []
  const scopeServices = selectedScope ? liveServices : []

  const loading = scopesQuery.isFetching || liveServicesQuery.isFetching
  const error = scopesQuery.error || liveServicesQuery.error
  const errorMessage =
    error instanceof Error ? error.message : error ? String(error) : "Failed to load scope"

  // List payload already embeds tools[] — no per-service /tools/list fan-out.
  const filteredServices = useMemo(() => {
    const statusSet = statusFilter.length > 0 ? new Set(statusFilter) : null
    return scopeServices.filter((service) => {
      if (
        statusSet &&
        !statusSet.has(deriveServiceDisplayStatus(service.state, service.effective_config))
      ) {
        return false
      }
      const needle = searchQuery.trim().toLowerCase()
      if (!needle) return true
      if (service.service_name.toLowerCase().includes(needle)) return true
      return (service.tools || []).some((tool) => {
        const displayName = tool.title?.trim() || tool.name
        const text = `${displayName} ${tool.description} ${tool.name}`.toLowerCase()
        return text.includes(needle)
      })
    })
  }, [scopeServices, searchQuery, statusFilter])

  const selectedSummary = scopes.find((summary) => scopeIdFromSummary(summary) === selectedScopeId)
  const selectedScopeTitle = selectedSummary ? scopeTitleFromSummary(selectedSummary, t) : ""
  const selectedTitle = selectedScopeTitle ? breadcrumbUppercase(selectedScopeTitle) : ""
  const gatewayStatusQuery = useGatewayStatusQuery()
  const wiredClientsQuery = useWiredClientsQuery()
  const mcpUrl = selectedScope
    ? scopeMcpUrl(selectedScope, gatewayStatusQuery.data, wiredClientsQuery.data)
    : null

  async function handleRefresh() {
    await Promise.all([
      scopesQuery.refetch(),
      liveServicesQuery.refetch(),
      gatewayStatusQuery.refetch(),
      wiredClientsQuery.refetch(),
    ])
  }

  function backToOverview() {
    setSelectedScopeId(null)
    setSearchQuery("")
  }

  return (
    <>
      {selectedScope ? (
        <WorkspaceBreadcrumb
          ariaLabel={t("navAgents")}
          subtitle={t("scopeConfigurationDescription")}
          crumbs={[
            {
              label: t("navAgents"),
              onClick: backToOverview,
            },
            { label: selectedTitle },
          ]}
        />
      ) : (
        <WorkspacePageHeader
          title={<h1 className="text-lg font-semibold">{t("navAgents")}</h1>}
          subtitle={t("allScopesDescription")}
        />
      )}

      <PanelCard className="flex h-full min-h-0 flex-1 flex-col gap-0 overflow-hidden p-0">
        {/* Mirror tools Tabs: default `gap-2` between toolbar and content + content `py-2` */}
        <div className="flex min-h-0 flex-1 flex-col gap-2 overflow-hidden">
          <div className={cn(WORKSPACE_TOOLBAR_CLASSNAME, "justify-end")}>
            {/* h-9 matches tools TabsList so toolbar height stays aligned */}
            <div className="flex h-9 min-w-0 shrink-0 flex-wrap items-center justify-end gap-2">
              {selectedScope ? (
                <UiverseSearchInput
                  id="scope-list-search"
                  placeholder={t("searchToolsAndServices")}
                  value={searchQuery}
                  onChange={setSearchQuery}
                />
              ) : null}
              {selectedScope ? (
                <ServicesFilterDialog
                  activeFilterCount={statusFilter.length}
                  onStatusFilterChange={setStatusFilter}
                  statusFilter={statusFilter}
                />
              ) : null}
              <Button size="sm" variant="outline" onClick={handleRefresh} disabled={loading}>
                <RefreshCwSpinIcon data-icon="inline-start" spinning={loading} />
                {t("refresh")}
              </Button>
            </div>
          </div>

          {selectedScope ? (
            <ScrollPane className="min-h-0 flex-1" innerClassName="px-4 py-4">
              {error ? (
                <PageError
                  title={t("scopeFailedToLoad")}
                  message={errorMessage}
                  onRefresh={handleRefresh}
                />
              ) : (
                <section className="flex flex-col gap-6">
                  <SettingsSection title={t("scopeProfile")}>
                    <SettingsRow
                      title={t("scopeProfileMcpUrl")}
                      description={
                        mcpUrl ? (
                          <span className="break-all font-mono" title={mcpUrl}>
                            {mcpUrl}
                          </span>
                        ) : (
                          t("scopeProfileMcpUrlDescription")
                        )
                      }
                    >
                      {mcpUrl ? (
                        <CodeBlockCopyButton value={mcpUrl} iconOnly />
                      ) : (
                        <span className="text-xs text-muted-foreground">—</span>
                      )}
                    </SettingsRow>
                  </SettingsSection>

                  <SettingsSection title={t("services")}>
                    {loading && !scopeServices.length ? (
                      <div className="px-4 py-3.5">
                        <PageSkeleton />
                      </div>
                    ) : !filteredServices.length ? (
                      <div className="px-4 py-3.5 text-sm text-muted-foreground">
                        {searchQuery ? t("noSearchResults") : t("noServices")}
                      </div>
                    ) : (
                      filteredServices.map((service) => (
                        <ScopeServiceRow
                          key={service.instance_id}
                          service={service}
                          onSelect={() => props.onOpenService?.(service)}
                        />
                      ))
                    )}
                    <SettingsCardAddRow label={t("add")} onClick={() => setAddServiceOpen(true)} />
                  </SettingsSection>

                  <SettingsSection title={t("mcpfs")}>
                    <McpfsScopeEntryRow
                      scopeId={selectedScope.type === "agent" ? selectedScope.agent_id : "store"}
                      onOpen={() =>
                        props.onOpenMcpfs?.(
                          selectedScope.type === "agent" ? selectedScope.agent_id : "store",
                        )
                      }
                    />
                  </SettingsSection>
                </section>
              )}
            </ScrollPane>
          ) : (
            <ScrollPane className="min-h-0 flex-1" innerClassName={WORKSPACE_LIST_INSET_CLASSNAME}>
              <FluidCardGrid>
                {error ? (
                  <PageError
                    className="col-span-full"
                    title={t("scopeFailedToLoad")}
                    message={errorMessage}
                    onRefresh={handleRefresh}
                  />
                ) : scopesQuery.isFetching && !scopes.length ? (
                  <PageSkeleton className="col-span-full" />
                ) : (
                  <>
                    {!scopes.length ? (
                      <PageEmpty
                        className="col-span-full"
                        title={t("noScopes")}
                        description={t("noScopesDescription")}
                      />
                    ) : (
                      scopes.map((summary) => {
                        const scopeId = scopeIdFromSummary(summary)
                        const title = scopeTitleFromSummary(summary, t)
                        const scoped = servicesForScope(liveServices, summary.scope)
                        return (
                          <ScopeListCard
                            key={scopeId}
                            title={title}
                            services={scoped}
                            onSelect={() => setSelectedScopeId(scopeId)}
                          />
                        )
                      })
                    )}
                    <AddScopeCard onSelect={() => setAddScopeOpen(true)} />
                  </>
                )}
              </FluidCardGrid>
            </ScrollPane>
          )}
        </div>
      </PanelCard>

      <AddServiceDialog
        initialScope={selectedScope ?? undefined}
        open={addServiceOpen}
        showTrigger={false}
        onOpenChange={setAddServiceOpen}
        onAdded={async (id) => {
          await Promise.all([
            id && props.onAddedAndConnecting?.(id),
            liveServicesQuery.refetch(),
            client.invalidateQueries({ queryKey: queryKeys.scopes }),
          ])
        }}
      />
      <AddAgentShellDialog
        agentIds={existingAgentIds}
        open={addScopeOpen}
        onOpenChange={setAddScopeOpen}
        onCreated={async (agentId) => {
          await client.invalidateQueries({ queryKey: queryKeys.scopes })
          setSelectedScopeId(agentId)
        }}
      />
    </>
  )
}

function AddScopeCard({ onSelect }: { onSelect: () => void }) {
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
      <span className="text-sm font-medium">{t("addScope")}</span>
    </div>
  )
}

function AddAgentShellDialog({
  agentIds,
  open,
  onOpenChange,
  onCreated,
}: {
  agentIds: string[]
  open: boolean
  onOpenChange: (open: boolean) => void
  onCreated: (agentId: string) => Promise<void>
}) {
  const { t } = useI18n()
  const [agentId, setAgentId] = useState("")
  const [submitting, setSubmitting] = useState(false)
  const trimmed = agentId.trim()
  const canSubmit = Boolean(trimmed) && !submitting

  async function onSubmit(event: React.FormEvent) {
    event.preventDefault()
    if (!trimmed) return
    setSubmitting(true)
    try {
      await createAgentShell(trimmed)
      toast.success(t("saved"))
      onOpenChange(false)
      setAgentId("")
      await onCreated(trimmed)
    } catch (error) {
      toast.error(error instanceof Error ? error.message : String(error))
    } finally {
      setSubmitting(false)
    }
  }

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        onOpenChange(next)
        if (!next) setAgentId("")
      }}
    >
      <DialogContent className={DIALOG_COMPACT_SIZE}>
        <form onSubmit={(event) => void onSubmit(event)}>
          <DialogHeader>
            <DialogTitle>{t("addScope")}</DialogTitle>
          </DialogHeader>
          <div className="grid gap-4 py-4">
            <Field>
              <FieldLabel htmlFor="add-agent-shell-id">{t("agentId")}</FieldLabel>
              <AgentIdPicker
                id="add-agent-shell-id"
                agentIds={agentIds}
                value={agentId}
                onChange={setAgentId}
              />
              <p className="mt-1 text-xs text-muted-foreground">{t("addAgentShellHint")}</p>
            </Field>
          </div>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
              {t("cancel")}
            </Button>
            <Button type="submit" disabled={!canSubmit}>
              {submitting ? (
                <Spinner data-icon="inline-start" />
              ) : (
                <PlusIcon data-icon="inline-start" />
              )}
              {submitting ? t("adding") : t("addScope")}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

function ScopeServiceRow({
  service,
  onSelect,
}: {
  service: ServiceInstance
  onSelect: () => void
}) {
  const { t } = useI18n()
  const title = service.display_name?.trim() || service.service_name
  const endpoint = getServiceEndpointLabel(service)
  const configLine = endpoint || service.service_name
  const status = deriveServiceDisplayStatus(service.state, service.effective_config)
  const toolCount = service.tool_count ?? service.tools?.length ?? 0
  const transport = getServiceTransport(service)
  const transportLabel =
    transport === "stdio" ? "stdio" : transport.includes("http") ? "http" : null
  const statusIcon =
    status === "connected" ? (
      <CircleCheckBigIcon className="size-3.5 shrink-0 text-emerald-500" />
    ) : status === "connecting" ? (
      <Loader2Icon className="size-3.5 shrink-0 animate-spin text-amber-500" />
    ) : status === "auth_required" ? (
      <LockKeyholeIcon
        aria-label={t("oauthLoginRequiredState")}
        className="size-3.5 shrink-0 text-amber-500"
      />
    ) : status === "error" ? (
      <AlertCircleIcon className="size-3.5 shrink-0 text-destructive" />
    ) : null
  const configPrefix = transportLabel ? `${transportLabel} · ` : ""

  return (
    <button
      type="button"
      className="flex w-full items-center justify-between gap-4 px-4 py-3.5 text-left transition-colors hover:bg-muted/40"
      onClick={onSelect}
    >
      <div className="min-w-0 flex-1 space-y-0.5">
        <div className="flex min-w-0 items-center gap-1">
          <span className="truncate text-sm leading-snug font-medium">{title}</span>
          {statusIcon}
          {toolCount > 0 ? (
            <span className="shrink-0 text-xs leading-normal lowercase text-muted-foreground">
              · {t("serviceRowToolCount", { count: toolCount })}
            </span>
          ) : null}
        </div>
        <p className="truncate text-xs leading-normal text-muted-foreground" title={configLine}>
          {configPrefix}
          {configLine}
        </p>
      </div>
      <ChevronRightIcon className="size-4 shrink-0 text-muted-foreground" />
    </button>
  )
}

function ScopeListCard({
  title,
  services,
  onSelect,
}: {
  title: string
  services: ServiceInstance[]
  onSelect: () => void
}) {
  const { t } = useI18n()
  const statusCounts = useMemo(() => {
    const counts: Record<ServiceDisplayStatus, number> = {
      connected: 0,
      connecting: 0,
      disconnected: 0,
      auth_required: 0,
      error: 0,
    }
    for (const service of services) {
      counts[deriveServiceDisplayStatus(service.state, service.effective_config)] += 1
    }
    return SCOPE_STATUS_ORDER.flatMap((status) => {
      const count = counts[status]
      if (count <= 0) return []
      return [{ status, count }]
    })
  }, [services])

  return (
    <div
      role="button"
      tabIndex={0}
      className={cn(
        "group relative z-[1] flex h-[9.5rem] cursor-pointer flex-col overflow-hidden rounded-lg border border-border/50 bg-card p-4 text-center",
        "shadow-[0_14px_28px_-20px_rgba(59,130,246,0.28)] transition-[border-color,background-color,box-shadow] duration-[400ms]",
        "hover:z-10 hover:border-sky-500/25 hover:bg-sky-50/90 hover:shadow-none dark:hover:bg-sky-950/40",
        "dark:shadow-[0_14px_28px_-20px_rgba(125,211,252,0.18)]",
      )}
      onClick={onSelect}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault()
          onSelect()
        }
      }}
    >
      <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 px-1">
        <span className="line-clamp-3 font-mono text-xl font-bold leading-snug tracking-tight text-foreground">
          {title}
        </span>
        {statusCounts.length ? (
          <p className="line-clamp-2 text-xs lowercase leading-5">
            {statusCounts.map(({ status, count }, index) => (
              <span key={status}>
                {index > 0 ? <span className="text-muted-foreground"> · </span> : null}
                <span className={SCOPE_STATUS_COLOR[status]}>
                  {count} {t(SERVICE_STATUS_LABEL_KEYS[status])}
                </span>
              </span>
            ))}
          </p>
        ) : (
          <p className="text-xs text-muted-foreground">
            {services.length} {t("services")}
          </p>
        )}
      </div>
    </div>
  )
}
