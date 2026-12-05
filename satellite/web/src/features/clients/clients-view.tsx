import { useEffect, useMemo, useRef, useState } from "react"

import {
  ChevronDownIcon,
  FolderIcon,
  PencilIcon,
  PlusIcon,
  SlidersHorizontalIcon,
  Trash2Icon,
} from "lucide-react"
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query"
import { useNavigate } from "react-router-dom"
import { toast } from "sonner"

import { PathBrowser } from "@/components/shared/path-browser"
import { UiverseSearchInput } from "@/components/shared/uiverse-search-input"
import { PageError, PageSkeleton } from "@/components/shared/page-states"
import { PanelCard } from "@/components/shared/panel-card"
import { WORKSPACE_TOOLBAR_CLASSNAME } from "@/components/shared/workspace-toolbar"
import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { ScrollPane } from "@/components/shared/scroll-pane"
import {
  WorkspaceBreadcrumb,
  WorkspacePageHeader,
} from "@/components/shared/workspace-page-header"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import {
  AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent, AlertDialogDescription,
  AlertDialogFooter, AlertDialogHeader, AlertDialogTitle,
} from "@/components/ui/alert-dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Textarea } from "@/components/ui/textarea"
import {
  useClientPluginMarketQuery,
  useClientPluginsQuery,
} from "@/features/clients/client-plugins-panel"
import { useClientLifecycle, useClientsQuery } from "@/features/clients/queries"
import { ClientDocumentDialog } from "@/features/clients/client-document-dialog"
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

function fieldLabel(key: string, t: (key: string) => string): string {
  if (key === "url") return t("clientDocumentMcpUrl")
  if (key === "type") return t("clientDocumentMcpType")
  return key
}

function fieldText(value: unknown): string {
  if (value == null) return ""
  if (typeof value === "string") return value
  if (typeof value === "number" || typeof value === "boolean") return String(value)
  try {
    return JSON.stringify(value, null, 2)
  } catch {
    return String(value)
  }
}

function parseFieldText(raw: string, original: unknown): unknown {
  if (typeof original === "number") {
    if (!raw.trim()) throw new Error("Empty number")
    const next = Number(raw)
    if (!Number.isFinite(next) || (Number.isInteger(next) && !Number.isSafeInteger(next))) {
      throw new Error("Invalid number")
    }
    return next
  }
  if (typeof original === "string") return raw
  if (typeof original === "boolean") return raw === "true"
  const parsed: unknown = JSON.parse(raw)
  if (original != null && (parsed === null || typeof parsed !== "object" || Array.isArray(parsed) !== Array.isArray(original))) {
    throw new Error("Invalid value type")
  }
  return parsed
}

type ClientsNavigate = (next: { clientId?: string; entryName?: string; workspace?: string }) => void

type ClientDocumentItem = ClientMcpItem & { value: unknown }

function isProjectScope(item: ClientMcpItem): boolean {
  return item.scope === "project_local" || item.scope === "project_shared"
}

function projectGroupKey(item: ClientMcpItem): string {
  return item.project || item.path || item.id
}

function projectGroupTitle(key: string): string {
  const trimmed = key.replace(/[\\/]+$/, "")
  const parts = trimmed.split(/[\\/]/).filter(Boolean)
  return parts[parts.length - 1] || key
}

function groupProjectItems(items: ClientDocumentItem[]): {
  key: string
  title: string
  path: string
  items: ClientDocumentItem[]
}[] {
  const groups = new Map<string, { key: string; title: string; path: string; items: ClientDocumentItem[] }>()
  for (const item of items) {
    if (!isProjectScope(item)) continue
    const key = projectGroupKey(item)
    const existing = groups.get(key)
    if (existing) {
      existing.items.push(item)
      continue
    }
    groups.set(key, {
      key,
      title: projectGroupTitle(key),
      path: item.project || item.path || key,
      items: [item],
    })
  }
  return Array.from(groups.values())
}

const FIELD_EDIT_DIALOG_SIZE =
  "@container flex max-h-none max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none h-[54.4dvh] w-[min(90vw,calc(54.4dvh*1.618))]"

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
  const [cardClientId, setCardClientId] = useState<string | null>(null)
  const [addOpen, setAddOpen] = useState(false)
  const [workspacePickerOpen, setWorkspacePickerOpen] = useState(false)
  const [deletingClient, setDeletingClient] = useState<ClientInventory | null>(null)

  const clients = data ?? EMPTY_CLIENTS
  const refreshing = isFetching || pluginsQuery.isFetching || marketQuery.isFetching
  const installedIds = useMemo(() => new Set(pluginsQuery.data?.plugins.map((plugin) => plugin.id)), [pluginsQuery.data])
  const cardClient = cardClientId
    ? (clients.find((client) => client.id === cardClientId) ?? null)
    : null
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
      saveClientDocument(client.id, {
        action: "edit",
        name: item.name,
        entry_id: item.id,
        value,
        revision: doc.revision,
      }, workspace),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["client-document"] })
      void queryClient.invalidateQueries({ queryKey: queryKeys.clients })
      toast.success(t("clientDocumentSaved"))
    },
    onError: (err) => toast.error(err instanceof Error ? err.message : String(err)),
  })
  const items: ClientDocumentItem[] = documentQuery.data?.items ?? []
  const agentItems = useMemo(() => items.filter((item) => !isProjectScope(item)), [items])
  const projectGroups = useMemo(() => groupProjectItems(items), [items])
  const named = items.filter((item) => item.name === entryName)
  const selected = items.find((item) => item.id === entryName) ?? (named.length === 1 ? named[0] : null)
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
  const orderedClients = useStickyListOrder(
    installedClients,
    (client) => client.id,
    compareClients,
  )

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
    showRemaining || remainingClients.length === 0
      ? filteredClients
      : visibleClients

  // Market entries detected on this machine that still need a plugin install.
  const detectedNotInstalledCount = useMemo(
    () =>
      (marketQuery.data?.plugins ?? []).filter(
        (entry) => Boolean(entry.detect) && !entry.installed,
      ).length,
    [marketQuery.data?.plugins],
  )

  const refresh = () => {
    void queryClient.invalidateQueries({ queryKey: queryKeys.clients })
    void queryClient.invalidateQueries({ queryKey: documentQueryKey })
  }

  const breadcrumb = selectedClient ? (
    <WorkspaceBreadcrumb
      ariaLabel={t("clientsWorkspaceTitle")}
      subtitle={
        entryName
          ? (selected ? sourceLabel(selected, t) : "")
          : t("clientsMcpCount", { count: items.length })
      }
      crumbs={[
        {
          label: t("clientsWorkspaceTitle"),
          onClick: () => onNavigate?.({}),
        },
        {
          label: selectedClient.label || selectedClient.id,
          onClick: entryName
            ? () => onNavigate?.({ clientId: selectedClient.id })
            : undefined,
        },
        ...(entryName ? [{ label: selected?.name ?? t("clientsServers") }] : []),
      ]}
    />
  ) : (
    <WorkspacePageHeader
      title={<h1 className="text-lg font-semibold">{t("clientsWorkspaceTitle")}</h1>}
      subtitle={t("clientsWorkspaceDescription", { count: filteredClients.length })}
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
          <div className="px-4 py-2">
            <PageError
              title={t("clientsLoadFailed")}
              message={error instanceof Error ? error.message : String(error)}
              onRefresh={refresh}
            />
          </div>
        ) : isPending ? (
          <div className="px-4 py-2">
            <PageSkeleton />
          </div>
        ) : selectedClient && entryName ? (
          documentQuery.isPending ? (
            <div className="px-4 py-2">
              <PageSkeleton />
            </div>
          ) : selected && isEntry(selected.value) && documentQuery.data ? (
            <ClientMcpEntryDetail
              key={selected.id}
              busy={saveEntry.isPending || !selected.writable}
              name={selected.name}
              value={selected.value}
              onSave={(next) => {
                saveEntry.mutate({
                  client: selectedClient,
                  doc: documentQuery.data,
                  item: selected,
                  value: next,
                })
              }}
            />
          ) : (
            <div className="px-4 py-2">
              <PageError
                title={t("clientDocumentLoadError")}
                message={t("clientDocumentEmpty")}
                onRefresh={() => onNavigate?.({ clientId: selectedClient.id })}
              />
            </div>
          )
        ) : selectedClient ? (
          <ScrollPane className="min-h-0 flex-1" innerClassName="px-4 py-4">
            <section className="flex flex-col gap-6">
              {documentQuery.isPending ? (
                <SettingsSection title={t("clientMcpWorkspaceTitle")}>
                  <div className="px-4 py-3.5">
                    <PageSkeleton />
                  </div>
                </SettingsSection>
              ) : documentQuery.isError ? (
                <SettingsSection title={t("clientMcpWorkspaceTitle")}>
                  <div className="px-4 py-3.5 text-sm text-muted-foreground">
                    {documentQuery.error.message}
                  </div>
                </SettingsSection>
              ) : projectGroups.length === 0 ? (
                <SettingsSection title={t("clientMcpWorkspaceTitle")}>
                  <SettingsRow
                    title={t("clientMcpWorkspaceEmptyTitle")}
                    description={workspace || t("clientMcpWorkspaceHint")}
                  >
                    <Button size="sm" onClick={() => setWorkspacePickerOpen(true)}>
                      <FolderIcon data-icon="inline-start" />
                      {workspace ? t("clientMcpChangeDirectory") : t("clientMcpSelectDirectory")}
                    </Button>
                  </SettingsRow>
                </SettingsSection>
              ) : (
                <>
                  {projectGroups.map((group) => (
                    <SettingsSection key={group.key} title={group.title} description={group.path}>
                      {group.items.length === 0 ? (
                        <div className="px-4 py-3.5 text-sm text-muted-foreground">
                          {t("clientMcpProjectEmpty")}
                        </div>
                      ) : (
                        group.items.map((item) => (
                          <ClientMcpEntryRow
                            key={item.id}
                            busy={saveEntry.isPending || !item.writable}
                            description={sourceLabel(item, t)}
                            name={item.name}
                            value={item.value}
                            onEdit={() =>
                              onNavigate?.({ clientId: selectedClient.id, entryName: item.id })
                            }
                            onToggle={(enabled) => {
                              if (!documentQuery.data || !item.writable || !isEntry(item.value)) return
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
                    </SettingsSection>
                  ))}
                  <SettingsSection>
                    <SettingsRow
                      title={t("clientMcpSelectDirectory")}
                      description={workspace || t("clientMcpWorkspaceHint")}
                    >
                      <Button size="sm" onClick={() => setWorkspacePickerOpen(true)}>
                        <FolderIcon data-icon="inline-start" />
                        {t("clientMcpChangeDirectory")}
                      </Button>
                    </SettingsRow>
                  </SettingsSection>
                </>
              )}

              <SettingsSection title={t("clientsServersAgent")}>
                {documentQuery.isPending ? (
                  <div className="px-4 py-3.5">
                    <PageSkeleton />
                  </div>
                ) : documentQuery.isError ? (
                  <div className="px-4 py-3.5 text-sm text-muted-foreground">
                    {documentQuery.error.message}
                  </div>
                ) : agentItems.length === 0 ? (
                  <div className="px-4 py-3.5 text-sm text-muted-foreground">
                    {t("clientDocumentEmpty")}
                  </div>
                ) : (
                  agentItems.map((item) => (
                    <ClientMcpEntryRow
                      key={item.id}
                      busy={saveEntry.isPending || !item.writable}
                      description={sourceLabel(item, t)}
                      name={item.name}
                      value={item.value}
                      onEdit={() =>
                        onNavigate?.({ clientId: selectedClient.id, entryName: item.id })
                      }
                      onToggle={(enabled) => {
                        if (!documentQuery.data || !item.writable || !isEntry(item.value)) return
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
              </SettingsSection>
              {documentQuery.data?.diagnostics.map((message) => <p key={message} className="text-sm text-muted-foreground">{message}</p>)}
            </section>
          </ScrollPane>
        ) : clientId ? (
          <div className="px-4 py-2">
            <PageError
              title={t("clientsLoadFailed")}
              message={t("noClients")}
              onRefresh={() => onNavigate?.({})}
            />
          </div>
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
                        onSettings={() => setCardClientId(client.id)}
                        onToggle={(enabled) => lifecycle.mutate({ client, action: enabled ? "activate" : "deactivate" })}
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

              {shared.size > 0 && <SettingsSection title={t("clientMcpCommon")}>
                {Array.from(shared.values()).map((item) => <SettingsRow key={item.id} title={item.name}
                  description={sourceLabel(item, t)}>
                  <Button size="sm" variant="outline" onClick={() =>
                    onNavigate?.({ clientId: item.readers[0], entryName: item.id })}>{t("clientsServers")}</Button>
                </SettingsRow>)}
              </SettingsSection>}
              <SettingsSection title={t("clientsAddCardLabel")}>
                <SettingsRow
                  title={t("clientsAddCardLabel")}
                  description={t("clientsDetectedNotInstalled", {
                    count: detectedNotInstalledCount,
                  })}
                >
                  <Button size="sm" onClick={() => setAddOpen(true)}>
                    <PlusIcon data-icon="inline-start" />
                    {t("clientsAddCardLabel")}
                  </Button>
                </SettingsRow>
              </SettingsSection>
            </section>
          </ScrollPane>
        )}
      </PanelCard>

      {cardClient ? (
        <ClientDocumentDialog key={`${cardClient.id}:${workspace}`} workspace={workspace} client={cardClient} onClose={() => setCardClientId(null)} />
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
          onNavigate?.({ clientId: selectedClient?.id, workspace: path })
        }}
      />

      <AlertDialog open={deletingClient !== null} onOpenChange={(open) => { if (!open) setDeletingClient(null) }}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t("clientsDeleteTitle", { client: deletingClient?.label })}</AlertDialogTitle>
            <AlertDialogDescription>{t("clientsDeleteHint")}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t("cancel")}</AlertDialogCancel>
            <AlertDialogAction variant="destructive" onClick={() => {
              if (deletingClient) lifecycle.mutate({ client: deletingClient, action: "delete" })
            }}>{t("delete")}</AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </>
  )
}

function ClientMcpEntryRow({
  busy,
  description,
  name,
  onEdit,
  onToggle,
  value,
}: {
  busy: boolean
  description: string
  name: string
  onEdit: () => void
  onToggle: (enabled: boolean) => void
  value: unknown
}) {
  const { t } = useI18n()
  const title = name
  const enabled = entryEnabled(value)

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
        <p className="truncate text-xs leading-normal text-muted-foreground" title={description}>
          {description}
        </p>
      </div>
      <div className="flex shrink-0 items-center gap-1">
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

function ClientMcpEntryDetail({
  busy,
  name,
  onSave,
  value,
}: {
  busy: boolean
  name: string
  onSave: (value: Record<string, unknown>) => void
  value: Record<string, unknown>
}) {
  const { t } = useI18n()
  const fieldKeys = Object.keys(value)

  return (
    <ScrollPane className="min-h-0 flex-1" innerClassName="px-4 py-4">
      <section className="flex flex-col gap-6">
        {fieldKeys.length === 0 ? (
          <SettingsSection title={name}>
            <div className="px-4 py-3.5 text-sm text-muted-foreground">
              {t("clientDocumentMcpEmpty")}
            </div>
          </SettingsSection>
        ) : (
          fieldKeys.map((key) => (
            <ClientMcpFieldSection
              key={key}
              busy={busy}
              fieldKey={key}
              label={fieldLabel(key, t)}
              value={value[key]}
              onSave={(next) => onSave({ ...value, [key]: next })}
            />
          ))
        )}
      </section>
    </ScrollPane>
  )
}

function ClientMcpFieldSection({
  busy,
  fieldKey,
  label,
  onSave,
  value,
}: {
  busy: boolean
  fieldKey: string
  label: string
  onSave: (value: unknown) => void
  value: unknown
}) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [draft, setDraft] = useState(() => fieldText(value))
  const multiline = value !== null && typeof value === "object"
  const isBoolean = typeof value === "boolean"
  const display = isBoolean ? String(value) : fieldText(value).trim() || "—"

  useEffect(() => {
    if (!open) return
    setDraft(fieldText(value))
  }, [open, value])

  function submit() {
    if (isBoolean) {
      onSave(draft === "true")
    } else {
      try {
        onSave(parseFieldText(draft, value))
      } catch {
        toast.error(t("clientDocumentUnsupportedValue"))
        return
      }
    }
    setOpen(false)
  }

  return (
    <SettingsSection title={label} description={fieldKey === label ? undefined : fieldKey}>
      <div className="flex items-center justify-between gap-4 px-4 py-3.5">
        <p
          className={cn(
            "min-w-0 flex-1 truncate text-sm leading-snug",
            multiline ? "font-mono text-xs" : "font-mono",
            display === "—" && "italic text-muted-foreground",
          )}
          title={display}
        >
          {display}
        </p>
        <Button
          type="button"
          variant="ghost"
          size="icon-sm"
          disabled={busy}
          aria-label={t("edit")}
          onClick={() => setOpen(true)}
        >
          <PencilIcon />
        </Button>
      </div>

      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent className={FIELD_EDIT_DIALOG_SIZE}>
          <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[480px]:px-5">
            <DialogTitle>{label}</DialogTitle>
          </DialogHeader>

          <div className="grid min-h-0 flex-1 grid-cols-1 gap-4 overflow-hidden px-4 py-4 @min-[480px]:grid-cols-2 @min-[480px]:gap-5 @min-[480px]:px-5">
            <div
              className={cn(
                "flex min-w-0 flex-col gap-2",
                multiline ? "min-h-0 overflow-hidden" : "",
              )}
            >
              <Label className="shrink-0 text-muted-foreground">{t("routeOriginalValue")}</Label>
              <div
                className={cn(
                  "overflow-auto rounded-md border bg-muted/30 px-3",
                  multiline ? "min-h-0 flex-1 py-2" : "flex h-9 items-center py-1",
                )}
              >
                <p
                  className={cn(
                    "break-words text-sm text-muted-foreground",
                    multiline ? "whitespace-pre-wrap font-mono text-xs" : "truncate font-mono",
                    display === "—" && "italic",
                  )}
                >
                  {display}
                </p>
              </div>
            </div>

            <div
              className={cn(
                "flex min-w-0 flex-col gap-2",
                multiline ? "min-h-0 overflow-hidden" : "",
              )}
            >
              <Label htmlFor={`client-mcp-field-draft-${fieldKey}`} className="shrink-0">
                {t("routeNewValue")}
              </Label>
              {isBoolean ? (
                <div className="flex h-9 items-center justify-between gap-3 rounded-md border px-3">
                  <span className="text-sm">{draft === "true" ? "true" : "false"}</span>
                  <Switch
                    checked={draft === "true"}
                    disabled={busy}
                    onCheckedChange={(checked) => setDraft(checked ? "true" : "false")}
                  />
                </div>
              ) : multiline ? (
                <Textarea
                  id={`client-mcp-field-draft-${fieldKey}`}
                  value={draft}
                  onChange={(event) => setDraft(event.target.value)}
                  className="min-h-0 flex-1 resize-none font-mono text-xs"
                  spellCheck={false}
                  autoFocus
                />
              ) : (
                <Input
                  id={`client-mcp-field-draft-${fieldKey}`}
                  value={draft}
                  onChange={(event) => setDraft(event.target.value)}
                  className="font-mono"
                  autoFocus
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      event.preventDefault()
                      submit()
                    }
                  }}
                />
              )}
            </div>
          </div>

          <div className="shrink-0 border-t px-5 py-3.5">
            <DialogFooter className="sm:justify-end">
              <DialogClose asChild>
                <Button type="button" variant="outline" disabled={busy}>
                  {t("cancel")}
                </Button>
              </DialogClose>
              <Button type="button" disabled={busy} onClick={submit}>
                {t("save")}
              </Button>
            </DialogFooter>
          </div>
        </DialogContent>
      </Dialog>
    </SettingsSection>
  )
}

function ClientSettingsRow({
  busy,
  client,
  onDelete,
  onOpen,
  onSettings,
  onToggle,
}: {
  busy: boolean
  client: ClientInventory
  onDelete: () => void
  onOpen: () => void
  onSettings: () => void
  onToggle: (enabled: boolean) => void
}) {
  const { t } = useI18n()
  const path = client.executable_path?.trim() || client.config_path?.trim() || ""
  const description = path || client.id

  return (
    <div className="flex items-center justify-between gap-4 px-4 py-3.5 transition-colors hover:bg-muted/40">
      <div className="min-w-0 flex-1 space-y-0.5">
        <button
          type="button"
          className="block max-w-full truncate text-left text-sm leading-snug font-medium underline-offset-4 hover:underline"
          onClick={onOpen}
        >
          {client.label || client.id}
        </button>
        <p className="truncate text-xs leading-normal text-muted-foreground" title={description}>
          {description}
        </p>
      </div>
      <div className="flex shrink-0 items-center gap-1">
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
        <Button
          type="button"
          variant="ghost"
          size="icon-sm"
          aria-label={t("clientDocumentTitle", { client: client.label })}
          onClick={onSettings}
        >
          <SlidersHorizontalIcon />
        </Button>
        <Switch
          checked={client.wired}
          disabled={busy}
          aria-label={client.wired ? t("clientsUnwire") : t("clientsWire")}
          onCheckedChange={onToggle}
        />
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
      <DialogContent className="sm:max-w-3xl" aria-describedby={undefined}>
        <DialogHeader>
          <DialogTitle>{t("clientMcpWorkspaceDialogTitle")}</DialogTitle>
        </DialogHeader>
        <div className="flex h-[min(60vh,28rem)] min-h-0 flex-col overflow-hidden">
          <PathBrowser
            active={open}
            initialPath={path}
            onPathChange={setPath}
          />
        </div>
        <DialogFooter>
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
  const [tab, setTab] = useState<"path" | "market">("path")
  const [path, setPath] = useState<string | null>(null)
  const canConfirm = tab === "path" && Boolean(path?.trim())

  function handleConfirm() {
    if (!canConfirm) return
    toast.message(t("clientsAddImportSoon"))
    onOpenChange(false)
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-3xl" aria-describedby={undefined}>
        <DialogHeader>
          <DialogTitle>{t("clientsAddTitle")}</DialogTitle>
        </DialogHeader>
        <Tabs
          value={tab}
          onValueChange={(value) => setTab(value as "path" | "market")}
          className="flex h-[min(60vh,28rem)] min-h-0 flex-col gap-2"
        >
          <TabsList variant="line" className="h-9 w-full shrink-0 justify-start">
            <TabsTrigger value="path" className="flex-none">
              {t("clientsAddTabPath")}
            </TabsTrigger>
            <TabsTrigger value="market" className="flex-none">
              {t("clientsAddMarket")}
            </TabsTrigger>
          </TabsList>

          <TabsContent value="path" className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden">
            <PathBrowser
              active={open && tab === "path"}
              initialPath={path}
              onPathChange={setPath}
            />
          </TabsContent>

          <TabsContent
            value="market"
            className="mt-0 flex min-h-0 flex-1 flex-col items-center justify-center overflow-hidden"
          >
            <Button variant="outline" onClick={onBrowseMarket}>
              {t("clientsAddMarketMore")}
            </Button>
          </TabsContent>
        </Tabs>
        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            {t("cancel")}
          </Button>
          <Button disabled={!canConfirm} onClick={handleConfirm}>
            {t("confirm")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
