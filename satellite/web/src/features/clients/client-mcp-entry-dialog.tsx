import { useEffect, useMemo, useRef, useState, type FormEvent, type ReactNode } from "react"
import { useQueryClient } from "@tanstack/react-query"
import { PencilIcon } from "lucide-react"
import { parse as parseToml, stringify as stringifyToml } from "smol-toml"
import { toast } from "sonner"

import { DefaultServiceIcon } from "@/components/shared/default-service-icon"
import { Alert, AlertDescription } from "@/components/ui/alert"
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
import { Field, FieldLabel } from "@/components/ui/field"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Textarea } from "@/components/ui/textarea"
import { ServiceConfigFormFields } from "@/features/services/service-config-form-fields"
import {
  configToFields,
  fieldsToConfig,
  type ServiceConfigFields,
} from "@/features/services/service-config-draft"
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
type AsideTab = "preview" | "edit" | "source"
type PreviewFormat = "json" | "toml"
type EntryDocItem = ClientMcpItem & { value: unknown }

const darkTabTrigger =
  "text-[#d4d4d4] data-[state=active]:bg-white/10 data-[state=active]:text-white"

/** Keys rewritten by the service connection form. */
const FORM_MANAGED_KEYS = new Set([
  "transport",
  "type",
  "command",
  "args",
  "url",
  "env",
  "environment",
  "headers",
  "workingDir",
  "cwd",
  "working_directory",
  "description",
  "auth",
])

function isEntry(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
}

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

function entryEnabled(value: unknown): boolean {
  if (!isEntry(value)) return true
  return value.enabled !== false
}

function normalizeClientEntry(value: Record<string, unknown>): Record<string, unknown> {
  const next: Record<string, unknown> = { ...value }

  if (!next.transport && typeof next.type === "string") {
    const kind = next.type.trim().toLowerCase()
    if (kind === "stdio") next.transport = "stdio"
    else if (
      kind === "http" ||
      kind === "sse" ||
      kind === "streamable-http" ||
      kind === "streamablehttp"
    ) {
      next.transport = "streamable-http"
    }
  }

  if (!next.transport) {
    if (typeof next.command === "string" && next.command.trim()) next.transport = "stdio"
    else if (typeof next.url === "string" && next.url.trim()) next.transport = "streamable-http"
  }

  if (!next.env && isEntry(next.environment)) next.env = next.environment

  if (!next.workingDir) {
    if (typeof next.cwd === "string") next.workingDir = next.cwd
    else if (typeof next.working_directory === "string") next.workingDir = next.working_directory
  }

  return next
}

/** True when the entry looks like a stdio/http MCP connection config. */
function canUseStructuredForm(value: unknown): value is Record<string, unknown> {
  if (!isEntry(value)) return false
  const normalized = normalizeClientEntry(value)
  if (typeof normalized.command === "string" && normalized.command.trim()) return true
  if (typeof normalized.url === "string" && normalized.url.trim()) return true
  const transport = typeof normalized.transport === "string" ? normalized.transport : ""
  return transport === "stdio" || transport === "streamable-http"
}

function clientEntryToFields(value: Record<string, unknown>): ServiceConfigFields {
  return configToFields(normalizeClientEntry(value))
}

function fieldsToClientEntry(
  fields: ServiceConfigFields,
  original: Record<string, unknown>,
): Record<string, unknown> {
  const config = fieldsToConfig(fields)
  const next: Record<string, unknown> = {}

  for (const [key, value] of Object.entries(original)) {
    if (!FORM_MANAGED_KEYS.has(key)) next[key] = value
  }

  const usedType = "type" in original && !("transport" in original)
  const usedEnvironment = "environment" in original && !("env" in original)
  const usedCwd = "cwd" in original
  const usedWorkingDirectory = "working_directory" in original && !("cwd" in original)

  if (usedType) {
    const previousType = typeof original.type === "string" ? original.type : ""
    next.type =
      config.transport === "stdio"
        ? "stdio"
        : previousType && previousType !== "stdio"
          ? previousType
          : "http"
  } else if ("transport" in original || config.transport) {
    next.transport = config.transport
  }

  if (typeof config.command === "string") next.command = config.command
  if (Array.isArray(config.args)) next.args = config.args
  if (typeof config.url === "string") next.url = config.url
  if (typeof config.description === "string") next.description = config.description
  if (config.headers && isEntry(config.headers)) next.headers = config.headers
  if (config.auth && isEntry(config.auth)) next.auth = config.auth

  if (config.env && isEntry(config.env)) {
    if (usedEnvironment) next.environment = config.env
    else next.env = config.env
  }

  if (typeof config.workingDir === "string" && config.workingDir) {
    if (usedCwd) next.cwd = config.workingDir
    else if (usedWorkingDirectory) next.working_directory = config.workingDir
    else next.workingDir = config.workingDir
  }

  // Drop opposite transport fields so client docs stay clean.
  if (config.transport === "stdio") {
    delete next.url
    delete next.headers
    delete next.auth
  } else {
    delete next.command
    delete next.args
    delete next.env
    delete next.environment
    delete next.cwd
    delete next.workingDir
    delete next.working_directory
  }

  return next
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
  const structured = canUseStructuredForm(item.value)
  const originalEntry = isEntry(item.value) ? item.value : {}

  const [tab, setTab] = useState<AsideTab>(initialTab)
  const [previewFormat, setPreviewFormat] = useState<PreviewFormat>(
    format === "toml" ? "toml" : "json",
  )
  const [configFields, setConfigFields] = useState<ServiceConfigFields>(() =>
    canUseStructuredForm(item.value) ? clientEntryToFields(item.value) : clientEntryToFields({}),
  )
  const [draftText, setDraftText] = useState("")
  const [draftName, setDraftName] = useState(item.name)
  const [renaming, setRenaming] = useState(false)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState("")
  const [stale, setStale] = useState(false)
  const nameInputRef = useRef<HTMLInputElement | null>(null)

  const enabled = entryEnabled(item.value)

  useEffect(() => {
    setDraftName(item.name)
    setRenaming(false)
    if (canUseStructuredForm(item.value)) {
      setConfigFields(clientEntryToFields(item.value))
    } else if (format) {
      const next = isEntry(item.value) ? item.value : {}
      setDraftText(
        !isEntry(item.value) && format === "json"
          ? JSON.stringify(item.value, null, 2)
          : serialize(next, format),
      )
    }
    setError("")
    setStale(false)
  }, [format, item.id, item.name, item.revision, item.value])

  useEffect(() => {
    setTab(initialTab)
  }, [initialTab, item.id])

  useEffect(() => {
    if (!renaming) return
    nameInputRef.current?.focus()
    nameInputRef.current?.select()
  }, [renaming])

  const draftEntry = useMemo(() => {
    if (structured) return fieldsToClientEntry(configFields, originalEntry)
    return null
  }, [structured, configFields, originalEntry])

  const previewName = draftName.trim() || item.name
  const previewEntry = draftEntry ?? (isEntry(item.value) ? item.value : {})
  const wrapped =
    serversKey != null
      ? { [serversKey]: { [previewName]: previewEntry } }
      : { [previewName]: previewEntry }
  const jsonPreviewText = serialize(wrapped, "json")
  const tomlPreviewText = serialize(wrapped, "toml")

  function resetDrafts() {
    setDraftName(item.name)
    setRenaming(false)
    if (canUseStructuredForm(item.value)) {
      setConfigFields(clientEntryToFields(item.value))
    } else if (format) {
      setDraftText(serialize(isEntry(item.value) ? item.value : {}, format))
    }
    setError("")
  }

  function cancel() {
    resetDrafts()
    onClose()
  }

  async function confirm() {
    if (!writable) {
      onClose()
      return
    }
    if (!format) return
    const nextName = draftName.trim()
    if (!nextName) {
      setError(t("clientDocumentNameRequired"))
      return
    }
    if (
      nextName !== item.name &&
      doc.items.some((row) => row.name === nextName && row.id !== item.id)
    ) {
      setError(t("clientDocumentDuplicate"))
      return
    }

    setSaving(true)
    setError("")
    try {
      let value: Record<string, unknown>
      if (structured) {
        value = fieldsToClientEntry(configFields, originalEntry)
      } else {
        const parsed: unknown =
          format === "toml"
            ? parseToml(draftText, { integersAsBigInt: "asNeeded" })
            : JSON.parse(draftText)
        if (!isEntry(parsed)) throw new Error(t("clientDocumentObjectRequired"))
        value = parsed
      }
      if (!isLosslessValue(value)) throw new Error(t("clientDocumentUnsupportedValue"))

      let updated: ClientDocument
      if (nextName === item.name) {
        updated = await saveClientDocument(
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
      } else {
        // Rename is add(new) + delete(old); edit cannot change the map key.
        updated = await saveClientDocument(
          client.id,
          {
            action: "add",
            name: nextName,
            value,
            revision: item.revision ?? doc.revision,
          },
          workspace,
        )
        updated = await saveClientDocument(
          client.id,
          {
            action: "delete",
            name: item.name,
            entry_id: item.id,
            revision: updated.revision,
          },
          workspace,
        )
      }
      cache.setQueryData(queryKeys.clientDocument(client.id, workspace), updated)
      void cache.invalidateQueries({ queryKey: queryKeys.clients })
      void cache.invalidateQueries({ queryKey: ["client-document"] })
      toast.success(t("clientDocumentSaved"))
      onClose()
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
    void confirm()
  }

  const confirmDisabled =
    saving ||
    stale ||
    !draftName.trim() ||
    (structured
      ? configFields.transport === "stdio"
        ? !configFields.command.trim()
        : !configFields.url.trim()
      : !draftText.trim())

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
          <DialogTitle className="truncate font-mono">{previewName}</DialogTitle>
          <DialogDescription className="sr-only">
            {t("clientDocumentEdit", { name: previewName })}
          </DialogDescription>
        </DialogHeader>

        <form className="flex min-h-0 flex-1 flex-col" onSubmit={onFormSubmit}>
          <div className="grid min-h-0 flex-1 grid-cols-1 grid-rows-[minmax(0,1fr)_auto] gap-4 overflow-hidden px-4 pb-4 pt-0 @min-[640px]:grid-cols-[auto_minmax(0,1fr)] @min-[640px]:grid-rows-1 @min-[640px]:gap-5 @min-[640px]:px-5 @min-[640px]:pb-4">
            <QuietScroll className="flex min-h-0 pt-4 @min-[640px]:h-full @min-[640px]:w-auto @min-[640px]:max-w-full @min-[640px]:aspect-[1/1.618]">
              <div className="m-auto flex w-full min-w-0 flex-col items-center gap-3 rounded-lg text-center">
                <span
                  aria-hidden
                  className="flex size-16 shrink-0 items-center justify-center text-muted-foreground"
                >
                  <DefaultServiceIcon className="size-16" />
                </span>
                <div className="min-w-0 w-full">
                  <div className="group/mcp-name relative mx-auto w-fit max-w-full">
                    {renaming && writable ? (
                      <input
                        ref={nameInputRef}
                        value={draftName}
                        disabled={saving || stale}
                        size={Math.max(draftName.length, 4)}
                        aria-label={t("name")}
                        className={cn(
                          "max-w-full bg-transparent px-7 text-center font-mono text-base font-semibold outline-none",
                          "border-0 border-b border-foreground/30 focus:border-foreground",
                        )}
                        onChange={(event) => setDraftName(event.target.value)}
                        onBlur={() => {
                          if (!draftName.trim()) setDraftName(item.name)
                          setRenaming(false)
                        }}
                        onKeyDown={(event) => {
                          if (event.key === "Enter") {
                            event.preventDefault()
                            if (!draftName.trim()) setDraftName(item.name)
                            setRenaming(false)
                          }
                          if (event.key === "Escape") {
                            event.preventDefault()
                            setDraftName(item.name)
                            setRenaming(false)
                          }
                        }}
                      />
                    ) : (
                      <p className="truncate px-7 font-mono text-base font-semibold">
                        {draftName.trim() || item.name}
                      </p>
                    )}
                    {writable && !renaming ? (
                      <Button
                        type="button"
                        variant="ghost"
                        size="icon-xs"
                        className="absolute top-1/2 right-0.5 -translate-y-1/2 opacity-0 transition-opacity group-hover/mcp-name:opacity-100 focus-visible:opacity-100"
                        aria-label={t("edit")}
                        title={t("edit")}
                        disabled={saving || stale}
                        onClick={() => setRenaming(true)}
                      >
                        <PencilIcon />
                      </Button>
                    ) : null}
                  </div>
                  <p
                    className={cn(
                      "mt-1 text-xs",
                      enabled ? "text-emerald-600 dark:text-emerald-500" : "text-muted-foreground",
                    )}
                  >
                    {t(enabled ? "statusConnected" : "statusDisconnected")}
                  </p>
                </div>
              </div>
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
                  <TabsTrigger value="source" className="flex-none">
                    {t("source")}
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
                  {structured ? (
                    <QuietScroll className="h-full">
                      <ServiceConfigFormFields
                        fields={configFields}
                        showOauth={Boolean(originalEntry.auth)}
                        supportsKeyring={false}
                        onFieldsChange={setConfigFields}
                      />
                    </QuietScroll>
                  ) : format ? (
                    <QuietScroll className="h-full">
                      <Field>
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
                    </QuietScroll>
                  ) : (
                    <p className="text-sm text-muted-foreground">{t("clientDocumentEmpty")}</p>
                  )}
                </TabsContent>

                <TabsContent
                  value="source"
                  className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  <QuietScroll className="h-full">
                    <Field>
                      <FieldLabel>{t("configFile")}</FieldLabel>
                      {item.path ? (
                        <div className="flex items-start gap-2">
                          <p className="min-w-0 flex-1 break-all font-mono text-sm text-muted-foreground">
                            {item.path}
                          </p>
                          <CodeBlockCopyButton value={item.path} iconOnly />
                        </div>
                      ) : (
                        <p className="text-sm text-muted-foreground">{t("configFileMissing")}</p>
                      )}
                    </Field>
                  </QuietScroll>
                </TabsContent>
              </Tabs>
            </aside>
          </div>

          <div className="shrink-0 border-t px-5 py-3.5">
            <DialogFooter className="sm:justify-end">
              <div className="flex flex-col-reverse gap-2 sm:flex-row">
                <Button type="button" variant="outline" disabled={saving} onClick={cancel}>
                  {t("cancel")}
                </Button>
                <Button type="submit" disabled={confirmDisabled}>
                  {saving ? t("saving") : t("confirm")}
                </Button>
              </div>
            </DialogFooter>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}
