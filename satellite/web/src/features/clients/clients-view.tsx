import { useEffect, useMemo, useRef, useState } from "react"

import { ChevronDownIcon, ChevronRightIcon, PencilIcon, PlusIcon, Trash2Icon } from "lucide-react"
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query"
import { useNavigate } from "react-router-dom"
import { toast } from "sonner"

import { PathBrowser } from "@/components/shared/path-browser"
import { DIALOG_CONTENT_SIZE } from "@/components/shared/dialog-size"
import { UiverseSearchInput } from "@/components/shared/uiverse-search-input"
import { PageError, PageSkeleton } from "@/components/shared/page-states"
import { PanelCard } from "@/components/shared/panel-card"
import { WORKSPACE_TOOLBAR_CLASSNAME } from "@/components/shared/workspace-toolbar"
import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { ScrollPane } from "@/components/shared/scroll-pane"
import { WorkspaceBreadcrumb, WorkspacePageHeader } from "@/components/shared/workspace-page-header"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog"
import { Switch } from "@/components/ui/switch"
import {
  useClientPluginMarketQuery,
  useClientPluginsQuery,
} from "@/features/clients/client-plugins-panel"
import { writeClientsWorkspace } from "@/features/clients/clients-workspace-cache"
import { useClientLifecycle, useClientsQuery } from "@/features/clients/queries"
import { ClientMcpEntryDialog } from "@/features/clients/client-mcp-entry-dialog"
import { ClientMcpAddDialog } from "@/features/clients/client-mcp-add-dialog"
import { sourceLabel } from "@/features/clients/mcp-source"
import { SettingsRow, SettingsSection } from "@/features/settings/settings-section"
import { useStickyListOrder } from "@/hooks/use-sticky-list-order"
import { useI18n } from "@/lib/i18n-context"
import {
  getClientDocument,
  saveClientDocument,
  type ClientDocument,
  type ClientInventory,
  type ClientMcpItem,
} from "@/lib/api"
import { queryKeys } from "@/lib/query-keys"
import { cn } from "@/lib/utils"

function isEntry(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
}

function entryEnabled(value: unknown): boolean {
  if (!isEntry(value)) return true
  return value.enabled !== false
}

/** stdio / http (or raw type) for the source path line — no status or tool counts. */
/** Command+args or URL — the connection config summary under the path. */
function mcpEntryConfigLine(value: unknown): string | null {
  if (!isEntry(value)) return null
  if (typeof value.command === "string" && value.command.trim()) {
    const args = Array.isArray(value.args)
      ? value.args
          .map((item) => String(item ?? ""))
          .filter(Boolean)
          .join(" ")
      : ""
    return [value.command.trim(), args].filter(Boolean).join(" ")
  }
  if (typeof value.url === "string" && value.url.trim()) return value.url.trim()
  return null
}

type ClientsNavigate = (next: { clientId?: string; entryName?: string; workspace?: string }) => void

type ClientDocumentItem = ClientMcpItem & { value: unknown }

function isGlobalScope(item: ClientMcpItem): boolean {
  return item.scope === "user"
}

function isProjectScope(item: ClientMcpItem): boolean {
  return item.scope === "project_local" || item.scope === "project_shared"
}

function projectFolderName(path: string): string {
  const trimmed = path.replace(/[\\/]+$/, "")
  const parts = trimmed.split(/[\\/]/).filter(Boolean)
  return parts[parts.length - 1] || path
}

const EMPTY_CLIENTS: ClientInventory[] = []

/** Hot agents — secondary to wired status; only orders within the same activation group. */
const HOT_CLIENT_IDS = ["claude", "pi", "codex", "opencode", "cursor", "gemini", "omp"] as const

const HOT_CLIENT_RANK = new Map<string, number>(HOT_CLIENT_IDS.map((id, index) => [id, index]))

/** Default list shows at least this many installed agents when available. */
const MIN_VISIBLE_INSTALLED = 5

function hotRank(clientId: string): number {
  return HOT_CLIENT_RANK.get(clientId) ?? Number.MAX_SAFE_INTEGER
}

function compareClients(a: ClientInventory, b: ClientInventory): number {
  if (a.wired !== b.wired) return a.wired ? -1 : 1
  const hot = hotRank(a.id) - hotRank(b.id)
  if (hot !== 0) return hot
  return (a.label || a.id).localeCompare(b.label || b.id, undefined, { sensitivity: "base" })
}

export function ClientsView({
  clientId,
  entryName,
  workspace = "",
  onNavigate,
}: {
  clientId?: string
  entryName?: string
  workspace?: string
  onNavigate?: ClientsNavigate
}) {
  const { t } = useI18n()
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const { data, isPending, isError, error, isFetching } = useClientsQuery(workspace)
  const lifecycle = useClientLifecycle()
  const pluginsQuery = useClientPluginsQuery()
  const marketQuery = useClientPluginMarketQuery()
  const [query, setQuery] = useState("")
  const [showRemaining, setShowRemaining] = useState(false)
  const [editingEntryId, setEditingEntryId] = useState<string | null>(null)
  const [addOpen, setAddOpen] = useState(false)
  const [mcpAddScope, setMcpAddScope] = useState<"user" | "project_shared" | null>(null)
  const [workspacePickerOpen, setWorkspacePickerOpen] = useState(false)
  const [clearingWorkspace, setClearingWorkspace] = useState(false)
  const [deletingClient, setDeletingClient] = useState<ClientInventory | null>(null)
  const workspaceLabel = workspace.trim() ? projectFolderName(workspace) : ""

  useEffect(() => {
    if (workspace.trim()) writeClientsWorkspace(workspace)
  }, [workspace])

  const clients = data ?? EMPTY_CLIENTS
  const refreshing = isFetching || pluginsQuery.isFetching || marketQuery.isFetching
  const installedIds = useMemo(
    () => new Set(pluginsQuery.data?.plugins.map((plugin) => plugin.id)),
    [pluginsQuery.data],
  )
  const selectedClient = clientId
    ? (clients.find((client) => client.id === clientId) ?? null)
    : null
  const documentQueryKey = queryKeys.clientDocument(selectedClient?.id ?? "", workspace)
  const documentQuery = useQuery({
    queryKey: documentQueryKey,
    queryFn: () => getClientDocument(selectedClient!.id, workspace),
    enabled: Boolean(selectedClient),
    gcTime: 0,
    retry: false,
  })
  const saveEntry = useMutation({
    mutationFn: async ({
      client,
      doc,
      item,
      value,
    }: {
      client: ClientInventory
      doc: ClientDocument
      item: ClientMcpItem
      value: Record<string, unknown>
    }) =>
      saveClientDocument(
        client.id,
        {
          action: "edit",
          name: item.name,
          entry_id: item.id,
          value,
          revision: item.revision ?? doc.revision,
        },
        workspace,
      ),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["client-document"] })
      void queryClient.invalidateQueries({ queryKey: queryKeys.clients })
      toast.success(t("clientDocumentSaved"))
    },
    onError: (err) => toast.error(err instanceof Error ? err.message : String(err)),
  })
  const items: ClientDocumentItem[] = documentQuery.data?.items ?? []
  const globalItems = useMemo(() => items.filter(isGlobalScope), [items])
  const projectItems = useMemo(
    () => (workspace.trim() ? items.filter(isProjectScope) : []),
    [items, workspace],
  )
  const selectedEntryId = useMemo(() => {
    if (!entryName) return null
    const byId = items.find((item) => item.id === entryName)
    if (byId) return byId.id
    const named = items.filter((item) => item.name === entryName)
    return named.length === 1 ? named[0]!.id : null
  }, [entryName, items])

  useEffect(() => {
    if (!selectedClient || !entryName || !selectedEntryId) return
    setEditingEntryId(selectedEntryId)
    onNavigate?.({ clientId: selectedClient.id })
  }, [selectedClient, entryName, selectedEntryId, onNavigate])

  const editingEntry =
    editingEntryId && documentQuery.data
      ? (documentQuery.data.items.find((item) => item.id === editingEntryId) ?? null)
      : null
  const shared = new Map<string, ClientMcpItem>()
  for (const client of clients) {
    for (const item of client.items ?? []) {
      if (item.readers.length > 1) shared.set(item.id, item)
    }
  }

  // Agents only lists installed adapters (active + inactive). not_installed lives in Plugins.
  const installedClients = useMemo(
    () =>
      clients.filter(
        (client) => client.wired || client.detected_by != null || installedIds.has(client.id),
      ),
    [clients, installedIds],
  )

  // Sticky list order: activate/deactivate keeps position until next enter.
  const orderedClients = useStickyListOrder(installedClients, (client) => client.id, compareClients)

  const filteredClients = useMemo(() => {
    const normalized = query.trim().toLowerCase()
    if (!normalized) return orderedClients
    return orderedClients.filter(
      (client) =>
        client.id.toLowerCase().includes(normalized) ||
        client.label.toLowerCase().includes(normalized),
    )
  }, [orderedClients, query])

  // Freeze the visible cut on enter so wiring does not reshuffle or yank rows forward.
  const visibleCutRef = useRef<number | null>(null)
  if (query.trim()) {
    visibleCutRef.current = null
  } else if (visibleCutRef.current === null && filteredClients.length > 0) {
    const activeCount = filteredClients.filter((client) => client.wired).length
    visibleCutRef.current = Math.min(
      filteredClients.length,
      Math.max(activeCount, Math.min(MIN_VISIBLE_INSTALLED, filteredClients.length)),
    )
  }

  const { visibleClients, remainingClients } = useMemo(() => {
    if (query.trim()) {
      return { visibleClients: filteredClients, remainingClients: [] as ClientInventory[] }
    }
    const cut = visibleCutRef.current ?? filteredClients.length
    return {
      visibleClients: filteredClients.slice(0, cut),
      remainingClients: filteredClients.slice(cut),
    }
  }, [filteredClients, query])

  const listedClients =
    showRemaining || remainingClients.length === 0 ? filteredClients : visibleClients

  // Market entries detected on this machine that still need a plugin install.
  const detectedNotInstalledCount = useMemo(
    () =>
      (marketQuery.data?.plugins ?? []).filter((entry) => Boolean(entry.detect) && !entry.installed)
        .length,
    [marketQuery.data?.plugins],
  )

  const refresh = () => {
    void queryClient.invalidateQueries({ queryKey: queryKeys.clients })
    void queryClient.invalidateQueries({ queryKey: documentQueryKey })
  }

  const breadcrumb = selectedClient ? (
    <WorkspaceBreadcrumb
      ariaLabel={t("clientsWorkspaceTitle")}
      subtitle={t("clientsDetailDescription")}
      crumbs={[
        {
          label: t("clientsWorkspaceTitle"),
          onClick: () => onNavigate?.({}),
        },
        {
          label: selectedClient.label || selectedClient.id,
        },
      ]}
    />
  ) : (
    <WorkspacePageHeader
      title={<h1 className="text-lg font-semibold">{t("clientsWorkspaceTitle")}</h1>}
      subtitle={t("clientsWorkspaceDescription")}
    />
  )

  return (
    <>
      {breadcrumb}

      <PanelCard className="@container flex h-full min-h-0 flex-1 flex-col gap-0 overflow-hidden p-0">
        <div className={WORKSPACE_TOOLBAR_CLASSNAME}>
          <div className="ml-auto flex min-w-0 shrink-0 flex-wrap items-center justify-end gap-2">
            {selectedClient ? null : (
              <UiverseSearchInput
                id="client-list-search"
                placeholder={t("searchClients")}
                value={query}
                onChange={setQuery}
              />
            )}
            <Button size="sm" variant="outline" onClick={refresh} disabled={refreshing}>
              <RefreshCwSpinIcon data-icon="inline-start" spinning={refreshing} />
              {t("refresh")}
            </Button>
          </div>
        </div>

        {isError ? (
          <PageError
            title={t("clientsLoadFailed")}
            message={error instanceof Error ? error.message : String(error)}
            onRefresh={refresh}
          />
        ) : isPending ? (
          <PageSkeleton />
        ) : selectedClient ? (
          <ScrollPane className="min-h-0 flex-1" innerClassName="px-4 py-4">
            <section className="flex flex-col gap-6">
              <SettingsSection title={`${t("clientsServersGlobal")} · ${globalItems.length}`}>
                {documentQuery.isPending ? (
                  <div className="px-4 py-3.5">
                    <PageSkeleton />
                  </div>
                ) : documentQuery.isError ? (
                  <div className="px-4 py-3.5 text-sm text-muted-foreground">
                    {documentQuery.error.message}
                  </div>
                ) : globalItems.length === 0 ? (
                  <div className="px-4 py-3.5 text-sm text-muted-foreground">
                    {t("clientDocumentEmpty")}
                  </div>
                ) : (
                  globalItems.map((item) => (
                    <ClientMcpEntryRow
                      key={item.id}
                      busy={saveEntry.isPending}
                      name={item.name}
                      value={item.value}
                      onEdit={() => setEditingEntryId(item.id)}
                      onToggle={(enabled) => {
                        if (!documentQuery.data || !isEntry(item.value)) return
                        saveEntry.mutate({
                          client: selectedClient,
                          doc: documentQuery.data,
                          item,
                          value: { ...item.value, enabled },
                        })
                      }}
                    />
                  ))
                )}
                <ClientMcpAddRow onAdd={() => setMcpAddScope("user")} />
              </SettingsSection>

              {workspace.trim() ? (
                <SettingsSection
                  title={`${workspaceLabel} · ${projectItems.length}`}
                  titleAction={
                    <Button
                      type="button"
                      variant="ghost"
                      size="icon-xs"
                      className="text-muted-foreground hover:text-destructive"
                      aria-label={t("clientMcpClearWorkspace")}
                      title={t("clientMcpClearWorkspace")}
                      onClick={() => setClearingWorkspace(true)}
                    >
                      <Trash2Icon />
                    </Button>
                  }
                >
                  {documentQuery.isPending ? (
                    <div className="px-4 py-3.5">
                      <PageSkeleton />
                    </div>
                  ) : documentQuery.isError ? (
                    <div className="px-4 py-3.5 text-sm text-muted-foreground">
                      {documentQuery.error.message}
                    </div>
                  ) : projectItems.length === 0 ? (
                    <div className="px-4 py-3.5 text-sm text-muted-foreground">
                      {t("clientMcpProjectEmpty")}
                    </div>
                  ) : (
                    projectItems.map((item) => (
                      <ClientMcpEntryRow
                        key={item.id}
                        busy={saveEntry.isPending}
                        name={item.name}
                        value={item.value}
                        onEdit={() => setEditingEntryId(item.id)}
                        onToggle={(enabled) => {
                          if (!documentQuery.data || !isEntry(item.value)) return
                          saveEntry.mutate({
                            client: selectedClient,
                            doc: documentQuery.data,
                            item,
                            value: { ...item.value, enabled },
                          })
                        }}
                      />
                    ))
                  )}
                  <ClientMcpAddRow onAdd={() => setMcpAddScope("project_shared")} />
                </SettingsSection>
              ) : null}

              <SettingsSection title={t("clientMcpSelectDirectory")}>
                <SettingsRow
                  title={t("clientMcpSelectDirectory")}
                  description={t("clientMcpWorkspaceHint")}
                >
                  <Button size="sm" onClick={() => setWorkspacePickerOpen(true)}>
                    {t("clientMcpSelectDirectory")}
                  </Button>
                </SettingsRow>
              </SettingsSection>
            </section>
          </ScrollPane>
        ) : clientId ? (
          <PageError
            title={t("clientsLoadFailed")}
            message={t("noClients")}
            onRefresh={() => onNavigate?.({})}
          />
        ) : (
          <ScrollPane className="min-h-0 flex-1" innerClassName="px-4 py-4">
            <section className="flex flex-col gap-6">
              <SettingsSection title={t("clientsWorkspaceTitle")}>
                {filteredClients.length ? (
                  <>
                    {listedClients.map((client) => (
                      <ClientSettingsRow
                        key={client.id}
                        busy={lifecycle.isPending}
                        client={client}
                        onOpen={() => onNavigate?.({ clientId: client.id })}
                        onDelete={() => setDeletingClient(client)}
                        onToggle={(enabled) =>
                          lifecycle.mutate({ client, action: enabled ? "activate" : "deactivate" })
                        }
                      />
                    ))}
                    {remainingClients.length > 0 ? (
                      <button
                        type="button"
                        className="flex w-full items-center justify-center gap-1 px-4 py-3 text-sm text-muted-foreground transition-colors hover:bg-muted/40 hover:text-foreground"
                        onClick={() => setShowRemaining((value) => !value)}
                      >
                        {showRemaining
                          ? t("clientsHideRemaining")
                          : t("clientsShowRemaining", { count: remainingClients.length })}
                        <ChevronDownIcon
                          className={cn(
                            "size-4 shrink-0 transition-transform",
                            showRemaining && "rotate-180",
                          )}
                        />
                      </button>
                    ) : null}
                  </>
                ) : (
                  <div className="px-4 py-3.5 text-sm text-muted-foreground">{t("noClients")}</div>
                )}
              </SettingsSection>

              {shared.size > 0 && (
                <SettingsSection title={t("clientMcpCommon")}>
                  {Array.from(shared.values()).map((item) => (
                    <SettingsRow key={item.id} title={item.name} description={sourceLabel(item, t)}>
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={() =>
                          onNavigate?.({ clientId: item.readers[0], entryName: item.id })
                        }
                      >
                        {t("clientsServers")}
                      </Button>
                    </SettingsRow>
                  ))}
                </SettingsSection>
              )}
              <SettingsSection title={t("clientsAddCardLabel")}>
                <div
                  role="button"
                  tabIndex={0}
                  className="flex cursor-pointer items-center justify-between gap-4 px-4 py-3.5 text-left transition-colors hover:bg-muted/40"
                  onClick={() => setAddOpen(true)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter" || event.key === " ") {
                      event.preventDefault()
                      setAddOpen(true)
                    }
                  }}
                >
                  <div className="min-w-0 flex-1 space-y-0.5">
                    <div className="text-sm leading-snug font-medium">
                      {t("clientsAddCardLabel")}
                    </div>
                    <p className="text-xs leading-normal text-muted-foreground">
                      {t("clientsDetectedNotInstalled", {
                        count: detectedNotInstalledCount,
                      })}
                    </p>
                  </div>
                  <ChevronRightIcon className="size-4 shrink-0 text-muted-foreground" aria-hidden />
                </div>
              </SettingsSection>
            </section>
          </ScrollPane>
        )}
      </PanelCard>

      {selectedClient && documentQuery.data && editingEntry ? (
        <ClientMcpEntryDialog
          key={`${selectedClient.id}:${editingEntry.id}:${workspace}`}
          client={selectedClient}
          doc={documentQuery.data}
          item={editingEntry}
          workspace={workspace}
          initialTab="edit"
          onClose={() => setEditingEntryId(null)}
        />
      ) : null}

      {selectedClient && documentQuery.data && mcpAddScope ? (
        <ClientMcpAddDialog
          key={`${selectedClient.id}:add:${mcpAddScope}:${workspace}`}
          client={selectedClient}
          doc={documentQuery.data}
          initialScope={mcpAddScope}
          workspace={workspace}
          onClose={() => setMcpAddScope(null)}
        />
      ) : null}

      <AddAgentDialog
        open={addOpen}
        onOpenChange={setAddOpen}
        onBrowseMarket={() => {
          setAddOpen(false)
          navigate("/plugins?tab=agents")
        }}
      />

      <WorkspacePathDialog
        open={workspacePickerOpen}
        initialPath={workspace || null}
        onOpenChange={setWorkspacePickerOpen}
        onConfirm={(path) => {
          setWorkspacePickerOpen(false)
          writeClientsWorkspace(path)
          onNavigate?.({ clientId: selectedClient?.id, workspace: path })
        }}
      />

      <AlertDialog open={clearingWorkspace} onOpenChange={setClearingWorkspace}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>
              {t("clientMcpClearWorkspaceTitle", { name: workspaceLabel })}
            </AlertDialogTitle>
            <AlertDialogDescription>{t("clientMcpClearWorkspaceHint")}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t("cancel")}</AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              onClick={() => {
                writeClientsWorkspace("")
                setClearingWorkspace(false)
                onNavigate?.({ clientId: selectedClient?.id, workspace: "" })
              }}
            >
              {t("clientMcpClearWorkspace")}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>

      <AlertDialog
        open={deletingClient !== null}
        onOpenChange={(open) => {
          if (!open) setDeletingClient(null)
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>
              {t("clientsDeleteTitle", { client: deletingClient?.label })}
            </AlertDialogTitle>
            <AlertDialogDescription>{t("clientsDeleteHint")}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t("cancel")}</AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              onClick={() => {
                if (deletingClient) lifecycle.mutate({ client: deletingClient, action: "delete" })
              }}
            >
              {t("delete")}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </>
  )
}

/** Footer "add MCP" row for one document section in an agent's config. */
function ClientMcpAddRow({ onAdd }: { onAdd: () => void }) {
  const { t } = useI18n()
  return (
    <button
      type="button"
      className="flex w-full items-center justify-center gap-1 px-4 py-3 text-sm text-muted-foreground transition-colors hover:bg-muted/40 hover:text-foreground"
      aria-label={t("add")}
      onClick={onAdd}
    >
      <PlusIcon className="size-4" />
    </button>
  )
}

function ClientMcpEntryRow({
  busy,
  name,
  onEdit,
  onToggle,
  value,
}: {
  busy: boolean
  name: string
  onEdit: () => void
  onToggle: (enabled: boolean) => void
  value: unknown
}) {
  const { t } = useI18n()
  const title = name
  const enabled = entryEnabled(value)
  const configLine = mcpEntryConfigLine(value)

  return (
    <div className="flex items-center justify-between gap-4 px-4 py-3.5 transition-colors hover:bg-muted/40">
      <div className="min-w-0 flex-1 space-y-0.5">
        <button
          type="button"
          className="block max-w-full truncate text-left text-sm leading-snug font-medium underline-offset-4 hover:underline"
          onClick={onEdit}
        >
          {title}
        </button>
        {configLine ? (
          <p className="truncate text-xs leading-normal text-muted-foreground" title={configLine}>
            {configLine}
          </p>
        ) : null}
      </div>
      <div className="flex shrink-0 items-center gap-2">
        <Button
          type="button"
          variant="ghost"
          size="icon-sm"
          disabled={busy || !isEntry(value)}
          aria-label={t("clientDocumentEdit", { name: title })}
          onClick={onEdit}
        >
          <PencilIcon />
        </Button>
        <Switch
          checked={enabled}
          disabled={busy || !isEntry(value)}
          aria-label={title}
          onCheckedChange={onToggle}
        />
      </div>
    </div>
  )
}

function ClientSettingsRow({
  busy,
  client,
  onDelete,
  onOpen,
  onToggle,
}: {
  busy: boolean
  client: ClientInventory
  onDelete: () => void
  onOpen: () => void
  onToggle: (enabled: boolean) => void
}) {
  const { t } = useI18n()
  const path = client.executable_path?.trim() || client.config_path?.trim() || ""
  const description = path || client.id
  const title = client.label || client.id

  return (
    <div
      role="button"
      tabIndex={0}
      className="flex cursor-pointer items-center justify-between gap-4 px-4 py-3.5 text-left transition-colors hover:bg-muted/40"
      onClick={onOpen}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault()
          onOpen()
        }
      }}
    >
      <div className="min-w-0 flex-1 space-y-0.5">
        <div className="truncate text-sm leading-snug font-medium">{title}</div>
        <p className="truncate text-xs leading-normal text-muted-foreground" title={description}>
          {description}
        </p>
      </div>
      <div className="flex shrink-0 items-center gap-2">
        <div
          role="group"
          className="flex items-center gap-2"
          onClick={(event) => event.stopPropagation()}
          onKeyDown={(event) => event.stopPropagation()}
        >
          <Button
            type="button"
            variant="ghost"
            size="icon-sm"
            disabled={busy}
            aria-label={t("clientsDeleteTitle", { client: client.label })}
            onClick={onDelete}
          >
            <Trash2Icon />
          </Button>
          <Switch
            checked={client.wired}
            disabled={busy}
            aria-label={client.wired ? t("clientsUnwire") : t("clientsWire")}
            onCheckedChange={onToggle}
          />
        </div>
        <ChevronRightIcon className="size-4 text-muted-foreground" aria-hidden />
      </div>
    </div>
  )
}

function WorkspacePathDialog({
  open,
  onOpenChange,
  initialPath,
  onConfirm,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  initialPath: string | null
  onConfirm: (path: string) => void
}) {
  const { t } = useI18n()
  const [path, setPath] = useState<string | null>(initialPath)
  useEffect(() => {
    if (open) setPath(initialPath)
  }, [open, initialPath])
  const canConfirm = Boolean(path?.trim())

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className={DIALOG_CONTENT_SIZE} aria-describedby={undefined}>
        <DialogHeader className="shrink-0 border-b px-6 py-4">
          <DialogTitle>{t("clientMcpWorkspaceDialogTitle")}</DialogTitle>
        </DialogHeader>
        <div className="flex min-h-0 flex-1 flex-col overflow-hidden px-6 py-4">
          <PathBrowser active={open} initialPath={path} onPathChange={setPath} />
        </div>
        <DialogFooter className="shrink-0 border-t px-6 py-3.5">
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            {t("cancel")}
          </Button>
          <Button
            disabled={!canConfirm}
            onClick={() => {
              const next = path?.trim()
              if (!next) return
              onConfirm(next)
            }}
          >
            {t("confirm")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function AddAgentDialog({
  open,
  onOpenChange,
  onBrowseMarket,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  onBrowseMarket: () => void
}) {
  const { t } = useI18n()
  const [path, setPath] = useState<string | null>(null)
  const canConfirm = Boolean(path?.trim())

  function handleConfirm() {
    if (!canConfirm) return
    toast.message(t("clientsAddImportSoon"))
    onOpenChange(false)
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className={DIALOG_CONTENT_SIZE} aria-describedby={undefined}>
        <DialogHeader className="shrink-0 border-b px-6 py-4">
          <DialogTitle>{t("clientsAddTitle")}</DialogTitle>
        </DialogHeader>
        <div className="flex min-h-0 flex-1 flex-col gap-2 overflow-hidden px-6 py-4">
          <PathBrowser active={open} initialPath={path} onPathChange={setPath} />
        </div>
        <DialogFooter className="shrink-0 border-t px-6 py-3.5 sm:justify-between">
          <Button variant="outline" onClick={onBrowseMarket}>
            {t("clientsAddMarketMore")}
          </Button>
          <div className="flex flex-col-reverse gap-2 sm:flex-row">
            <Button variant="outline" onClick={() => onOpenChange(false)}>
              {t("cancel")}
            </Button>
            <Button disabled={!canConfirm} onClick={handleConfirm}>
              {t("confirm")}
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
