import { useEffect, useState } from "react"
import { useQuery, useQueryClient } from "@tanstack/react-query"
import { PencilIcon, PlusIcon, TerminalIcon, Trash2Icon } from "lucide-react"
import { parse as parseToml, stringify as stringifyToml } from "smol-toml"
import { toast } from "sonner"

import { PageError, PageSkeleton } from "@/components/shared/page-states"
import { Alert, AlertDescription } from "@/components/ui/alert"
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
import { Button } from "@/components/ui/button"
import {
  CodeBlock,
  CodeBlockBody,
  CodeBlockCopyButton,
  CodeBlockHeader,
  CodeBlockTitle,
} from "@/components/ui/code-block"
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Textarea } from "@/components/ui/textarea"
import { useClientVersionQuery } from "@/features/clients/queries"
import { sourceLabel } from "./mcp-source"
import {
  ApiError,
  getClientDocument,
  saveClientDocument,
  type ClientDocument,
  type ClientDocumentChange,
  type ClientInventory,
} from "@/lib/api"
import { appApiUrl } from "@/lib/api/client"
import { useI18n } from "@/lib/i18n-context"
import { queryKeys } from "@/lib/query-keys"
import { cn } from "@/lib/utils"

type Format = NonNullable<ClientDocument["format"]>
type Draft = {
  action: "add" | "edit"
  name: string
  text: string
  revision: string
  entry_id?: string
}
type FormatTab = "json" | "toml" | "mcp"

function isEntry(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
}

// The API carries JSON. Reject values which JS would silently change in transit.
function isLosslessValue(value: unknown): boolean {
  if (typeof value === "number")
    return Number.isFinite(value) && (!Number.isInteger(value) || Number.isSafeInteger(value))
  if (typeof value === "bigint" || value instanceof Date) return false
  if (value !== null && typeof value === "object")
    return Object.values(value).every(isLosslessValue)
  return true
}

function serialize(value: Record<string, unknown>, format: Format) {
  return format === "toml" ? stringifyToml(value).trimEnd() : JSON.stringify(value, null, 2)
}

function Preview({ title, text }: { title: string; text: string }) {
  return (
    <CodeBlock className="flex min-h-0 flex-1 flex-col overflow-hidden">
      <CodeBlockHeader>
        <CodeBlockTitle>{title}</CodeBlockTitle>
        <CodeBlockCopyButton value={text} />
      </CodeBlockHeader>
      <CodeBlockBody fill nativeScroll>
        {text}
      </CodeBlockBody>
    </CodeBlock>
  )
}

function AgentStatusPanel({
  client,
  entryCount,
}: {
  client: ClientInventory
  entryCount: number | null
}) {
  const { t } = useI18n()
  const [broken, setBroken] = useState(false)
  const src = broken ? null : appApiUrl(`/plugins/${client.id}/icon`)

  return (
    <div className="m-auto flex w-full min-w-0 flex-col items-center gap-3 rounded-lg text-center">
      <span
        aria-hidden
        className="flex size-16 shrink-0 items-center justify-center text-muted-foreground"
      >
        {src ? (
          <img
            src={src}
            alt=""
            className="size-16 object-contain"
            onError={() => setBroken(true)}
          />
        ) : (
          <TerminalIcon className="size-16" />
        )}
      </span>
      <div className="min-w-0 w-full">
        <p className="truncate font-mono text-base font-semibold">{client.label || client.id}</p>
        {entryCount !== null ? (
          <p className="mt-1 text-xs text-muted-foreground">
            {t("clientsMcpCount", { count: entryCount })}
          </p>
        ) : null}
      </div>
    </div>
  )
}

export function ClientDocumentDialog({
  client,
  workspace,
  onClose,
}: {
  client: ClientInventory
  workspace: string
  onClose: () => void
}) {
  const { t } = useI18n()
  const cache = useQueryClient()
  const version = useClientVersionQuery(client.id, client.detected_by !== null && !client.version)
  const queryKey = queryKeys.clientDocument(client.id, workspace)
  const query = useQuery({
    queryKey,
    queryFn: () => getClientDocument(client.id, workspace),
    // External config may contain credentials. Read it on open, never keep it after close,
    // and never silently replace a snapshot while someone is editing it.
    gcTime: 0,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    retry: false,
  })
  const doc = query.data
  const [draft, setDraft] = useState<Draft | null>(null)
  const [deleting, setDeleting] = useState<{
    name: string
    revision: string
    entry_id: string
  } | null>(null)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState("")
  const [stale, setStale] = useState(false)
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [tab, setTab] = useState<FormatTab>("mcp")

  useEffect(() => {
    if (!doc) return
    if (doc.items.some((item) => item.id === selectedId)) return
    setSelectedId(doc.items[0]?.id ?? null)
  }, [doc, selectedId])

  function startDraft(action: Draft["action"], name: string, value?: unknown, entryId?: string) {
    if (!doc?.format) return
    const text =
      action === "edit" && !isEntry(value) && doc.format === "json"
        ? JSON.stringify(value, null, 2)
        : serialize(isEntry(value) ? value : {}, doc.format)
    const item = entryId ? doc.items.find((row) => row.id === entryId) : undefined
    setDraft({
      action,
      name,
      text,
      revision: item?.revision ?? doc.revision,
      entry_id: entryId,
    })
    setError("")
  }

  async function reload() {
    const next = await query.refetch()
    if (next.isError) return
    setDraft(null)
    setDeleting(null)
    setError("")
    setStale(false)
  }

  async function save(change: ClientDocumentChange) {
    setSaving(true)
    setError("")
    try {
      const updated = await saveClientDocument(client.id, change, workspace)
      cache.setQueryData(queryKey, updated)
      void cache.invalidateQueries({ queryKey: queryKeys.clients })
      void cache.invalidateQueries({ queryKey: ["client-document"] })
      setDraft(null)
      if (change.action === "add" || change.action === "edit") {
        setSelectedId(updated.items.find((item) => item.name === change.name)?.id ?? null)
      }
      toast.success(t("clientDocumentSaved"))
    } catch (err) {
      if (err instanceof ApiError && err.status === 409 && err.code === "config_conflict")
        setStale(true)
      else setError(err instanceof Error ? err.message : String(err))
    } finally {
      setSaving(false)
      setDeleting(null)
    }
  }

  function saveDraft() {
    if (!draft || !doc?.format) return
    const name = draft.action === "add" ? draft.name.trim() : draft.name
    if (!name || (draft.action === "add" && doc.items.some((item) => item.name === name))) {
      setError(t(name ? "clientDocumentDuplicate" : "clientDocumentNameRequired"))
      return
    }
    try {
      const value: unknown =
        doc.format === "toml"
          ? parseToml(draft.text, { integersAsBigInt: "asNeeded" })
          : JSON.parse(draft.text)
      if (!isEntry(value)) throw new Error(t("clientDocumentObjectRequired"))
      if (!isLosslessValue(value)) throw new Error(t("clientDocumentUnsupportedValue"))
      void save({
        action: draft.action,
        name,
        value,
        revision: draft.revision,
        entry_id: draft.entry_id,
      })
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }

  const busy = saving || query.isFetching
  const format = doc?.format
  const key = doc?.servers_key
  const writable = Boolean(format && key && doc?.path)
  const items = doc?.items ?? []
  const selectedEntry = items.find((item) => item.id === selectedId)
  const previewEntry =
    selectedEntry && isEntry(selectedEntry.value)
      ? { name: selectedEntry.name, value: selectedEntry.value }
      : null
  const native =
    previewEntry &&
    (key
      ? { [key]: { [previewEntry.name]: previewEntry.value } }
      : { [previewEntry.name]: previewEntry.value })
  const tomlPreviewText = native ? serialize(native, "toml") : null
  const jsonPreviewText = native ? serialize(native, "json") : null

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open && !saving) onClose()
      }}
    >
      <DialogContent
        className={cn(
          "@container flex max-h-none max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none",
          "h-[54.4dvh] w-[min(90vw,calc(54.4dvh*1.618))]",
        )}
      >
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[640px]:px-5">
          <DialogTitle>{t("clientDocumentTitle", { client: client.label })}</DialogTitle>
          {(version.data || client.version || doc?.path) && (
            <span className="break-all font-mono text-xs text-muted-foreground">
              {[version.data || client.version, doc?.path].filter(Boolean).join(" · ")}
            </span>
          )}
        </DialogHeader>

        <div className="grid min-h-0 flex-1 grid-cols-1 grid-rows-[minmax(0,1fr)_auto] gap-4 overflow-hidden px-4 pb-4 pt-0 @min-[640px]:grid-cols-[auto_minmax(0,1fr)] @min-[640px]:grid-rows-1 @min-[640px]:gap-5 @min-[640px]:px-5 @min-[640px]:pb-4">
          <div className="min-h-0 overflow-x-hidden overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden flex pt-4 @min-[640px]:h-full @min-[640px]:w-auto @min-[640px]:max-w-full @min-[640px]:aspect-[1/1.618]">
            {query.isPending ? (
              <PageSkeleton />
            ) : (
              <AgentStatusPanel client={client} entryCount={doc ? items.length : null} />
            )}
          </div>

          <aside className="flex h-full min-h-0 min-w-0 w-full flex-col max-h-[min(40dvh,20rem)] overflow-hidden pt-2 @min-[640px]:h-full @min-[640px]:max-h-none">
            {query.isPending ? (
              <PageSkeleton />
            ) : draft && format ? (
              <form
                className="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto [scrollbar-width:none]"
                onSubmit={(event) => {
                  event.preventDefault()
                  saveDraft()
                }}
              >
                <h3 className="shrink-0 text-sm font-medium">
                  {t(draft.action === "add" ? "clientDocumentAdd" : "clientDocumentEdit", {
                    name: draft.name,
                  })}
                </h3>
                {error ? (
                  <Alert variant="destructive">
                    <AlertDescription>{error}</AlertDescription>
                  </Alert>
                ) : null}
                <FieldGroup className="min-h-0 flex-1">
                  <Field>
                    <FieldLabel htmlFor="client-entry-name">{t("name")}</FieldLabel>
                    <Input
                      id="client-entry-name"
                      value={draft.name}
                      disabled={draft.action === "edit" || saving}
                      onChange={(event) => setDraft({ ...draft, name: event.target.value })}
                    />
                  </Field>
                  <Field className="min-h-0 flex-1">
                    <FieldLabel htmlFor="client-entry-body">
                      {t("clientDocumentValue", { format: format.toUpperCase() })}
                    </FieldLabel>
                    <Textarea
                      id="client-entry-body"
                      className="min-h-0 flex-1 font-mono"
                      spellCheck={false}
                      value={draft.text}
                      disabled={saving}
                      onChange={(event) => setDraft({ ...draft, text: event.target.value })}
                    />
                  </Field>
                </FieldGroup>
              </form>
            ) : doc?.has_documents ? (
              <Tabs
                value={tab}
                onValueChange={(value) => setTab(value as FormatTab)}
                className="flex min-h-0 flex-1 flex-col gap-3 overflow-hidden @min-[640px]:gap-4"
              >
                <div className="flex h-9 w-full shrink-0 items-center justify-between gap-2">
                  <TabsList
                    variant="line"
                    className="h-9 w-fit max-w-full justify-start overflow-x-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden"
                  >
                    <TabsTrigger value="json" className="flex-none">
                      {t("clientDocumentTabJson")}
                    </TabsTrigger>
                    <TabsTrigger value="toml" className="flex-none">
                      {t("clientDocumentTabToml")}
                    </TabsTrigger>
                    <TabsTrigger value="mcp" className="flex-none">
                      {t("clientDocumentTabMcp")}
                    </TabsTrigger>
                  </TabsList>
                  <Button size="sm" variant="ghost" disabled={busy} onClick={() => void reload()}>
                    {t("refresh")}
                  </Button>
                </div>

                <TabsContent
                  value="json"
                  className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  {jsonPreviewText ? (
                    <Preview title="JSON" text={jsonPreviewText} />
                  ) : (
                    <p className="text-sm text-muted-foreground">{t("clientDocumentEmpty")}</p>
                  )}
                </TabsContent>

                <TabsContent
                  value="toml"
                  className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  {tomlPreviewText ? (
                    <Preview title="TOML" text={tomlPreviewText} />
                  ) : (
                    <p className="text-sm text-muted-foreground">{t("clientDocumentEmpty")}</p>
                  )}
                </TabsContent>

                <TabsContent
                  value="mcp"
                  className="mt-0 flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto [scrollbar-width:none]"
                >
                  {query.isError ? (
                    <PageError
                      title={t("clientDocumentLoadError")}
                      message={query.error.message}
                      onRefresh={() => void reload()}
                    />
                  ) : null}
                  {error ? (
                    <Alert variant="destructive">
                      <AlertDescription>{error}</AlertDescription>
                    </Alert>
                  ) : null}
                  {stale ? (
                    <Alert>
                      <AlertDescription>
                        <p>{t("clientDocumentStale")}</p>
                        <Button
                          size="sm"
                          variant="outline"
                          disabled={busy}
                          onClick={() => void reload()}
                        >
                          {t("clientDocumentReload")}
                        </Button>
                      </AlertDescription>
                    </Alert>
                  ) : null}

                  <section className="flex flex-col gap-2">
                    {doc.diagnostics.map((message) => (
                      <p key={message} className="text-xs text-muted-foreground">
                        {message}
                      </p>
                    ))}
                    {items.map((item) => (
                      <div
                        key={item.id}
                        className={cn(
                          "flex items-center gap-2 rounded-md border px-2 py-1.5",
                          selectedId === item.id && "border-border bg-muted/40",
                        )}
                      >
                        <button
                          type="button"
                          className="min-w-0 flex-1 truncate px-1 py-1 text-left font-mono text-sm"
                          onClick={() => setSelectedId(item.id)}
                        >
                          {item.name}
                          <span
                            className="block truncate text-xs text-muted-foreground"
                            title={sourceLabel(item, t)}
                          >
                            {sourceLabel(item, t)}
                          </span>
                        </button>
                        <Button
                          size="icon-sm"
                          variant="ghost"
                          aria-label={t("clientDocumentEdit", { name: item.name })}
                          disabled={busy || stale}
                          onClick={() => startDraft("edit", item.name, item.value, item.id)}
                        >
                          <PencilIcon />
                        </Button>
                        <Button
                          size="icon-sm"
                          variant="ghost"
                          aria-label={t("clientDocumentDelete", { name: item.name })}
                          disabled={busy || stale}
                          onClick={() =>
                            setDeleting({
                              name: item.name,
                              revision: item.revision ?? doc.revision,
                              entry_id: item.id,
                            })
                          }
                        >
                          <Trash2Icon />
                        </Button>
                      </div>
                    ))}

                    {writable && (
                      <button
                        type="button"
                        disabled={busy || stale}
                        aria-label={t("clientDocumentAdd")}
                        className="flex items-center justify-center gap-1 rounded-md border border-dashed px-2 py-1.5 text-muted-foreground transition-colors hover:border-border hover:bg-muted/40 hover:text-foreground disabled:pointer-events-none disabled:opacity-50"
                        onClick={() => startDraft("add", "")}
                      >
                        <PlusIcon className="size-4" />
                      </button>
                    )}
                  </section>
                </TabsContent>
              </Tabs>
            ) : doc && !writable ? (
              <Alert>
                <AlertDescription>{t("clientDocumentDetectOnly")}</AlertDescription>
              </Alert>
            ) : query.isError ? (
              <PageError
                title={t("clientDocumentLoadError")}
                message={query.error.message}
                onRefresh={() => void reload()}
              />
            ) : (
              <p className="text-sm text-muted-foreground">{t("clientDocumentHint")}</p>
            )}
          </aside>
        </div>

        <div className="shrink-0 border-t px-5 py-3.5">
          <DialogFooter className="sm:justify-end">
            {draft ? (
              <div className="flex flex-col-reverse gap-2 sm:flex-row">
                <Button
                  type="button"
                  variant="outline"
                  disabled={saving}
                  onClick={() => {
                    setDraft(null)
                    setError("")
                  }}
                >
                  {t("cancel")}
                </Button>
                <Button
                  type="button"
                  disabled={busy || stale || !draft.name.trim() || !draft.text.trim()}
                  onClick={saveDraft}
                >
                  {t("save")}
                </Button>
              </div>
            ) : (
              <DialogClose asChild>
                <Button type="button" variant="outline">
                  {t("close")}
                </Button>
              </DialogClose>
            )}
          </DialogFooter>
        </div>

        <AlertDialog
          open={deleting !== null}
          onOpenChange={(open) => {
            if (!open) setDeleting(null)
          }}
        >
          <AlertDialogContent>
            <AlertDialogHeader>
              <AlertDialogTitle>
                {deleting ? t("clientDocumentDelete", { name: deleting.name }) : t("delete")}
              </AlertDialogTitle>
              <AlertDialogDescription className="break-all">
                {t("clientDocumentDeleteHint", { path: doc?.path })}
              </AlertDialogDescription>
            </AlertDialogHeader>
            <AlertDialogFooter>
              <AlertDialogCancel>{t("cancel")}</AlertDialogCancel>
              <AlertDialogAction
                variant="destructive"
                disabled={busy || stale}
                onClick={() => {
                  if (deleting) void save({ action: "delete", ...deleting })
                }}
              >
                {t("delete")}
              </AlertDialogAction>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>
      </DialogContent>
    </Dialog>
  )
}
