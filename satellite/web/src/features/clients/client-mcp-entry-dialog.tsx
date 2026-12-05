import { useEffect, useState, type FormEvent, type ReactNode } from "react"
import { useQueryClient } from "@tanstack/react-query"
import { parse as parseToml, stringify as stringifyToml } from "smol-toml"
import { toast } from "sonner"

import { DefaultServiceIcon } from "@/components/shared/default-service-icon"
import { Button } from "@/components/ui/button"
import {
  CodeBlock,
  CodeBlockActions,
  CodeBlockBody,
  CodeBlockCopyButton,
  CodeBlockHeader,
} from "@/components/ui/code-block"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Alert, AlertDescription } from "@/components/ui/alert"
import { Input } from "@/components/ui/input"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Textarea } from "@/components/ui/textarea"
import {
  ApiError,
  saveClientDocument,
  type ClientDocument,
  type ClientInventory,
  type ClientMcpItem,
} from "@/lib/api"
import { useI18n } from "@/lib/i18n-context"
import { queryKeys } from "@/lib/query-keys"
import { cn } from "@/lib/utils"

type Format = NonNullable<ClientDocument["format"]>
type AsideTab = "preview" | "edit"
type PreviewFormat = "json" | "toml"

type EntryDocItem = ClientMcpItem & { value: unknown }

const darkTabTrigger =
  "text-[#d4d4d4] data-[state=active]:bg-white/10 data-[state=active]:text-white"

function isEntry(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
}

function isLosslessValue(value: unknown): boolean {
  if (typeof value === "number")
    return Number.isFinite(value) && (!Number.isInteger(value) || Number.isSafeInteger(value))
  if (typeof value === "bigint" || value instanceof Date) return false
  if (value !== null && typeof value === "object") return Object.values(value).every(isLosslessValue)
  return true
}

function serialize(value: Record<string, unknown>, format: Format) {
  return format === "toml" ? stringifyToml(value).trimEnd() : JSON.stringify(value, null, 2)
}

function entryEnabled(value: unknown): boolean {
  if (!isEntry(value)) return true
  return value.enabled !== false
}

function QuietScroll({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <div
      className={cn(
        "min-h-0 overflow-x-hidden overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden",
        className,
      )}
    >
      {children}
    </div>
  )
}

function EntryPreviewCard({
  jsonText,
  tomlText,
  previewFormat,
  onPreviewFormatChange,
}: {
  jsonText: string | null
  tomlText: string | null
  previewFormat: PreviewFormat
  onPreviewFormatChange: (format: PreviewFormat) => void
}) {
  const text = previewFormat === "json" ? jsonText : tomlText
  if (!text) {
    return <p className="text-sm text-muted-foreground">—</p>
  }

  return (
    <CodeBlock
      variant="response"
      className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-lg border-0 bg-[#1d1e22] p-0.5 text-white shadow-[0_4px_30px_rgba(0,0,0,0.5)]"
    >
      <CodeBlockHeader
        variant="response"
        className="shrink-0 border-0 bg-transparent px-2.5 py-2.5 text-[#d4d4d4]"
      >
        <Tabs
          value={previewFormat}
          onValueChange={(value) => onPreviewFormatChange(value as PreviewFormat)}
          className="gap-0"
        >
          <TabsList className="h-8 w-fit bg-white/5">
            <TabsTrigger value="json" className={darkTabTrigger}>
              JSON
            </TabsTrigger>
            <TabsTrigger value="toml" className={darkTabTrigger}>
              TOML
            </TabsTrigger>
          </TabsList>
        </Tabs>
        <CodeBlockActions>
          <CodeBlockCopyButton
            value={text}
            className="text-[#d4d4d4] hover:bg-[#6e7281] hover:text-white"
          />
        </CodeBlockActions>
      </CodeBlockHeader>
      <CodeBlockBody variant="response" fill bare className="bg-transparent p-0 text-white">
        <div className="min-h-0 flex-1 overflow-auto px-2.5 pb-2.5 font-mono text-sm leading-relaxed text-[#b6cea8] whitespace-pre-wrap [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
          {text}
        </div>
      </CodeBlockBody>
    </CodeBlock>
  )
}

/** Service-card chrome for one MCP entry in an agent config document. */
export function ClientMcpEntryDialog({
  client,
  doc,
  item,
  workspace,
  initialTab = "preview",
  onClose,
}: {
  client: ClientInventory
  doc: ClientDocument
  item: EntryDocItem
  workspace: string
  initialTab?: AsideTab
  onClose: () => void
}) {
  const { t } = useI18n()
  const cache = useQueryClient()
  const format = doc.format
  const serversKey = doc.servers_key
  const writable = Boolean(format && serversKey && doc.path)

  const [tab, setTab] = useState<AsideTab>(initialTab)
  const [previewFormat, setPreviewFormat] = useState<PreviewFormat>(format === "toml" ? "toml" : "json")
  const [draftText, setDraftText] = useState("")
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState("")
  const [stale, setStale] = useState(false)

  const enabled = entryEnabled(item.value)
  const entryValue = isEntry(item.value) ? item.value : {}

  useEffect(() => {
    if (!format) return
    const next = isEntry(item.value) ? item.value : {}
    setDraftText(
      !isEntry(item.value) && format === "json"
        ? JSON.stringify(item.value, null, 2)
        : serialize(next, format),
    )
    setError("")
    setStale(false)
  }, [format, item.id, item.revision, item.value])

  useEffect(() => {
    setTab(initialTab)
  }, [initialTab, item.id])

  const wrapped =
    serversKey != null
      ? { [serversKey]: { [item.name]: entryValue } }
      : { [item.name]: entryValue }
  const jsonPreviewText = serialize(wrapped, "json")
  const tomlPreviewText = serialize(wrapped, "toml")

  function cancelEditing() {
    if (!format) return
    setDraftText(serialize(entryValue, format))
    setError("")
    setTab("preview")
  }

  async function save() {
    if (!format || !writable) return
    setSaving(true)
    setError("")
    try {
      const value: unknown =
        format === "toml"
          ? parseToml(draftText, { integersAsBigInt: "asNeeded" })
          : JSON.parse(draftText)
      if (!isEntry(value)) throw new Error(t("clientDocumentObjectRequired"))
      if (!isLosslessValue(value)) throw new Error(t("clientDocumentUnsupportedValue"))
      const updated = await saveClientDocument(
        client.id,
        {
          action: "edit",
          name: item.name,
          entry_id: item.id,
          value,
          revision: item.revision ?? doc.revision,
        },
        workspace,
      )
      cache.setQueryData(queryKeys.clientDocument(client.id, workspace), updated)
      void cache.invalidateQueries({ queryKey: queryKeys.clients })
      void cache.invalidateQueries({ queryKey: ["client-document"] })
      toast.success(t("clientDocumentSaved"))
      setTab("preview")
    } catch (err) {
      if (err instanceof ApiError && err.status === 409 && err.code === "config_conflict") {
        setStale(true)
      } else {
        setError(err instanceof Error ? err.message : String(err))
      }
    } finally {
      setSaving(false)
    }
  }

  function onFormSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (tab === "edit") void save()
  }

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
          "h-[68dvh] w-[min(90vw,calc(68dvh*1.618))]",
        )}
      >
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[640px]:px-5">
          <DialogTitle className="truncate font-mono">{item.name}</DialogTitle>
          <DialogDescription className="sr-only">
            {t("clientDocumentEdit", { name: item.name })}
          </DialogDescription>
        </DialogHeader>

        <form className="flex min-h-0 flex-1 flex-col" onSubmit={onFormSubmit}>
          <div className="grid min-h-0 flex-1 grid-cols-1 grid-rows-[minmax(0,1fr)_auto] gap-4 overflow-hidden px-4 pb-4 pt-0 @min-[640px]:grid-cols-[auto_minmax(0,1fr)] @min-[640px]:grid-rows-1 @min-[640px]:gap-5 @min-[640px]:px-5 @min-[640px]:pb-4">
            <QuietScroll className="flex min-h-0 pt-4 @min-[640px]:h-full @min-[640px]:w-auto @min-[640px]:max-w-full @min-[640px]:aspect-[1/1.618]">
              <button
                type="button"
                className="m-auto flex w-full min-w-0 cursor-default flex-col items-center gap-3 rounded-lg text-center outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50"
                aria-label={item.name}
              >
                <span
                  aria-hidden
                  className="flex size-16 shrink-0 items-center justify-center text-muted-foreground"
                >
                  <DefaultServiceIcon className="size-16" />
                </span>
                <div className="min-w-0 w-full">
                  <p className="truncate font-mono text-base font-semibold">{item.name}</p>
                  <p
                    className={cn(
                      "mt-1 text-xs",
                      enabled
                        ? "text-emerald-600 dark:text-emerald-500"
                        : "text-muted-foreground",
                    )}
                  >
                    {t(enabled ? "statusConnected" : "statusDisconnected")}
                  </p>
                </div>
              </button>
            </QuietScroll>

            <aside className="flex h-full min-h-0 min-w-0 w-full flex-col max-h-[min(40dvh,20rem)] overflow-hidden pt-2 @min-[640px]:h-full @min-[640px]:max-h-none">
              <Tabs
                value={tab}
                onValueChange={(value) => setTab(value as AsideTab)}
                className="flex min-h-0 flex-1 flex-col gap-3 @min-[640px]:gap-4"
              >
                <TabsList
                  variant="line"
                  className="h-9 w-fit max-w-full shrink-0 justify-start overflow-x-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden"
                >
                  <TabsTrigger value="preview" className="flex-none">
                    Preview
                  </TabsTrigger>
                  <TabsTrigger value="edit" className="flex-none" disabled={!writable}>
                    {t("edit")}
                  </TabsTrigger>
                </TabsList>

                {error ? (
                  <Alert variant="destructive">
                    <AlertDescription>{error}</AlertDescription>
                  </Alert>
                ) : null}
                {stale ? (
                  <Alert>
                    <AlertDescription>{t("clientDocumentStale")}</AlertDescription>
                  </Alert>
                ) : null}

                <TabsContent
                  value="preview"
                  className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  <EntryPreviewCard
                    jsonText={jsonPreviewText}
                    tomlText={tomlPreviewText}
                    previewFormat={previewFormat}
                    onPreviewFormatChange={setPreviewFormat}
                  />
                </TabsContent>

                <TabsContent
                  value="edit"
                  className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  {format ? (
                    <QuietScroll className="h-full">
                      <FieldGroup className="min-h-0 flex-1">
                        <Field>
                          <FieldLabel htmlFor="client-mcp-entry-name">{t("name")}</FieldLabel>
                          <Input id="client-mcp-entry-name" value={item.name} disabled />
                        </Field>
                        <Field className="min-h-0 flex-1">
                          <FieldLabel htmlFor="client-mcp-entry-body">
                            {t("clientDocumentValue", { format: format.toUpperCase() })}
                          </FieldLabel>
                          <Textarea
                            id="client-mcp-entry-body"
                            className="min-h-40 flex-1 font-mono"
                            spellCheck={false}
                            value={draftText}
                            disabled={saving || stale}
                            onChange={(event) => setDraftText(event.target.value)}
                          />
                        </Field>
                      </FieldGroup>
                    </QuietScroll>
                  ) : (
                    <p className="text-sm text-muted-foreground">{t("clientDocumentEmpty")}</p>
                  )}
                </TabsContent>
              </Tabs>
            </aside>
          </div>

          <div className="shrink-0 border-t px-5 py-3.5">
            <DialogFooter className="sm:justify-end">
              {tab === "edit" ? (
                <div className="flex flex-col-reverse gap-2 sm:flex-row">
                  <Button type="button" variant="outline" disabled={saving} onClick={cancelEditing}>
                    {t("cancel")}
                  </Button>
                  <Button type="submit" disabled={saving || stale || !draftText.trim()}>
                    {saving ? t("saving") : t("save")}
                  </Button>
                </div>
              ) : (
                <Button type="button" variant="outline" onClick={onClose}>
                  {t("close")}
                </Button>
              )}
            </DialogFooter>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}
