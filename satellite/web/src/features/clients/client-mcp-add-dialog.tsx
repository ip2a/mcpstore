import { useEffect, useMemo, useState, type FormEvent } from "react"
import { useQueryClient } from "@tanstack/react-query"
import { toast } from "sonner"

import { DIALOG_SIZE } from "@/components/shared/dialog-size"
import { DialogFormFooter } from "@/components/shared/dialog-form"
import { FieldCollapsible } from "@/components/shared/field-collapsible"
import { KeyValuePairsEditor } from "@/components/shared/key-value-pairs-editor"
import { ScrollPane } from "@/components/shared/scroll-pane"
import { Alert, AlertDescription } from "@/components/ui/alert"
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
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { InputGroup, InputGroupAddon, InputGroupInput } from "@/components/ui/input-group"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import {
  draftToEntry,
  emptyMcpEntryDraft,
  schemaSupportsKind,
  type McpEntryDraft,
  type McpEntryKind,
} from "@/features/clients/client-entry-mapping"
import {
  saveClientDocument,
  type ClientDocument,
  type ClientDocumentSection,
  type ClientInventory,
} from "@/lib/api"
import { useI18n } from "@/lib/i18n-context"
import { queryKeys } from "@/lib/query-keys"

type PreviewFormat = "json" | "toml"
type AsideTab = "preview" | "profile"

const darkTabTrigger =
  "text-[#d4d4d4] data-[state=active]:bg-white/10 data-[state=active]:text-white"

/**
 * Add one MCP entry to an agent's own config document.
 *
 * The form is intentionally generic; `draftToEntry` maps it into the client's
 * native schema using the plugin manifest rules (supported fields, command
 * shape, env key, remote type member). The write goes to the chosen declared
 * document section, so the entry lands where the agent reads it.
 */
export function ClientMcpAddDialog({
  client,
  doc,
  initialScope,
  workspace = "",
  onClose,
}: {
  client: ClientInventory
  doc: ClientDocument
  initialScope?: ClientDocumentSection["scope"]
  workspace?: string
  onClose: () => void
}) {
  const { t } = useI18n()
  const cache = useQueryClient()
  const schema = client.entry_schema
  const sections = doc.sections ?? []
  const [name, setName] = useState("")
  const [kind, setKind] = useState<McpEntryKind>("stdio")
  const [draft, setDraft] = useState<McpEntryDraft>(emptyMcpEntryDraft)
  const [sectionScope, setSectionScope] = useState<ClientDocumentSection["scope"]>(
    initialScope ?? sections[0]?.scope ?? "user",
  )
  const [asideTab, setAsideTab] = useState<AsideTab>("preview")
  const [previewFormat, setPreviewFormat] = useState<PreviewFormat>(
    doc.format === "toml" ? "toml" : "json",
  )
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState("")

  const section = useMemo(
    () => sections.find((item) => item.scope === sectionScope) ?? sections[0] ?? null,
    [sections, sectionScope],
  )
  const supportsStdio = schema ? schemaSupportsKind(schema, "stdio") : false
  const supportsHttp = schema ? schemaSupportsKind(schema, "http") : false

  useEffect(() => {
    setPreviewFormat(section?.format === "toml" ? "toml" : "json")
  }, [section?.format])

  const preview = useMemo(() => {
    if (!schema) return ""
    const entry = draftToEntry(schema, kind, draft)
    const wrapped = { [name.trim() || "<name>"]: entry }
    return previewFormat === "toml" ? toToml(wrapped) : JSON.stringify(wrapped, null, 2)
  }, [draft, kind, name, schema, previewFormat])

  const canSubmit =
    Boolean(schema) &&
    Boolean(section) &&
    name.trim().length > 0 &&
    !saving &&
    !docHasName(doc, name)

  function update(patch: Partial<McpEntryDraft>) {
    setDraft((current) => ({ ...current, ...patch }))
  }

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    if (!schema || !section || !canSubmit) return
    setSaving(true)
    setError("")
    try {
      const entry = draftToEntry(schema, kind, draft)
      if (Object.keys(entry).length === 0) {
        throw new Error(t("clientDocumentObjectRequired"))
      }
      const updated = await saveClientDocument(
        client.id,
        {
          action: "add",
          name: name.trim(),
          value: entry,
          revision: section.revision || doc.revision,
          scope: section.scope,
        },
        workspace,
      )
      cache.setQueryData(queryKeys.clientDocument(client.id, workspace), updated)
      void cache.invalidateQueries({ queryKey: queryKeys.clients })
      void cache.invalidateQueries({ queryKey: ["client-document"] })
      toast.success(t("clientMcpAddAdded", { client: client.label }))
      onClose()
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog open onOpenChange={(open) => !open && !saving && onClose()}>
      <DialogContent className={DIALOG_SIZE}>
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[560px]:px-5">
          <DialogTitle>{t("clientMcpAddTitle", { client: client.label })}</DialogTitle>
          <DialogDescription className="sr-only">{t("clientMcpAddDescription")}</DialogDescription>
        </DialogHeader>

        {!schema ? (
          <div className="flex min-h-0 flex-1 items-center justify-center px-6 py-6 text-sm text-muted-foreground">
            {t("clientMcpAddNoSchema")}
          </div>
        ) : (
          <form className="@container flex min-h-0 flex-1 flex-col" onSubmit={onSubmit}>
            <div className="grid min-h-0 flex-1 grid-cols-1 grid-rows-[minmax(0,1fr)_auto] gap-4 overflow-hidden px-4 pb-4 pt-0 @min-[560px]:grid-cols-[minmax(0,25rem)_minmax(280px,1fr)] @min-[560px]:grid-rows-1 @min-[560px]:gap-5 @min-[560px]:px-5 @min-[560px]:pb-4">
              <ScrollPane className="min-h-0 pt-4 @min-[560px]:min-h-0">
                <FieldGroup className="gap-5 pr-1">
                  <div className="grid gap-4 sm:grid-cols-[minmax(0,1fr)_auto] sm:items-end">
                    <Field>
                      <FieldLabel htmlFor="client-mcp-add-name">{t("name")}</FieldLabel>
                      <Input
                        id="client-mcp-add-name"
                        value={name}
                        placeholder={t("clientMcpAddNamePlaceholder")}
                        required
                        autoFocus
                        onChange={(event) => setName(event.target.value)}
                      />
                    </Field>
                    <Field className="sm:min-w-[10rem]">
                      <FieldLabel>{t("clientMcpAddKind")}</FieldLabel>
                      <Tabs value={kind} onValueChange={(value) => setKind(value as McpEntryKind)}>
                        <TabsList className="grid h-9 w-full grid-cols-2">
                          <TabsTrigger value="stdio" disabled={!supportsStdio}>
                            stdio
                          </TabsTrigger>
                          <TabsTrigger value="http" disabled={!supportsHttp}>
                            http
                          </TabsTrigger>
                        </TabsList>
                      </Tabs>
                    </Field>
                  </div>

                  {kind === "stdio" ? (
                    <Field>
                      <FieldLabel htmlFor="client-mcp-add-command">
                        {t("clientMcpAddCommand")}
                      </FieldLabel>
                      <Input
                        id="client-mcp-add-command"
                        value={draft.command}
                        placeholder={t("clientMcpAddCommandPlaceholder")}
                        onChange={(event) => update({ command: event.target.value })}
                      />
                    </Field>
                  ) : (
                    <Field>
                      <FieldLabel htmlFor="client-mcp-add-url">{t("clientMcpAddUrl")}</FieldLabel>
                      <InputGroup>
                        <InputGroupAddon align="inline-start">url</InputGroupAddon>
                        <InputGroupInput
                          id="client-mcp-add-url"
                          value={draft.url}
                          placeholder="https://example.com/mcp"
                          onChange={(event) => update({ url: event.target.value })}
                        />
                      </InputGroup>
                    </Field>
                  )}

                  {kind === "stdio" ? (
                    <FieldCollapsible title={t("envVars")} defaultOpen>
                      <KeyValuePairsEditor
                        idPrefix="client-mcp-add-env"
                        defaultEmptyRow
                        value={draft.envText}
                        keyPlaceholder="TOKEN"
                        valuePlaceholder="..."
                        onChange={(envText) => update({ envText })}
                      />
                    </FieldCollapsible>
                  ) : (
                    <FieldCollapsible title={t("headers")}>
                      <KeyValuePairsEditor
                        idPrefix="client-mcp-add-headers"
                        defaultEmptyRow
                        valueField="textarea"
                        value={draft.headersText}
                        keyPlaceholder="Authorization"
                        valuePlaceholder="Bearer ..."
                        onChange={(headersText) => update({ headersText })}
                      />
                    </FieldCollapsible>
                  )}
                </FieldGroup>
              </ScrollPane>

              <aside className="flex h-full min-h-0 min-w-0 w-full flex-col overflow-hidden pt-2 max-h-[min(40dvh,20rem)] @min-[560px]:max-h-none">
                <Tabs
                  value={asideTab}
                  onValueChange={(value) => setAsideTab(value as AsideTab)}
                  className="flex min-h-0 flex-1 flex-col gap-3 @min-[560px]:gap-4"
                >
                  <TabsList
                    variant="line"
                    className="h-9 w-fit max-w-full shrink-0 justify-start overflow-x-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden"
                  >
                    <TabsTrigger value="preview" className="flex-none">
                      {t("preview")}
                    </TabsTrigger>
                    <TabsTrigger value="profile" className="flex-none">
                      {t("profile")}
                    </TabsTrigger>
                  </TabsList>

                  {error ? (
                    <Alert variant="destructive">
                      <AlertDescription>{error}</AlertDescription>
                    </Alert>
                  ) : null}

                  <TabsContent
                    value="preview"
                    className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                  >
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
                          onValueChange={(value) => setPreviewFormat(value as PreviewFormat)}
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
                            value={preview}
                            className="text-[#d4d4d4] hover:bg-[#6e7281] hover:text-white"
                          />
                        </CodeBlockActions>
                      </CodeBlockHeader>
                      <CodeBlockBody
                        variant="response"
                        fill
                        bare
                        className="bg-transparent p-0 text-white"
                      >
                        <div className="min-h-0 flex-1 overflow-auto px-2.5 pb-2.5 font-mono text-sm leading-relaxed whitespace-pre-wrap text-[#b6cea8] [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
                          {preview}
                        </div>
                      </CodeBlockBody>
                    </CodeBlock>
                  </TabsContent>

                  <TabsContent value="profile" className="mt-0 min-h-0 flex-1 overflow-hidden">
                    <div className="flex h-full min-h-0 flex-col gap-5 overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
                      {sections.length > 1 ? (
                        <Field>
                          <FieldLabel>{t("clientMcpAddSection")}</FieldLabel>
                          <Tabs
                            value={sectionScope}
                            onValueChange={(value) =>
                              setSectionScope(value as ClientDocumentSection["scope"])
                            }
                          >
                            <TabsList className="grid h-9 w-full grid-cols-2">
                              {sections.map((item) => (
                                <TabsTrigger key={item.scope} value={item.scope}>
                                  {t(item.scope === "user" ? "clientMcpUser" : "clientMcpProject")}
                                </TabsTrigger>
                              ))}
                            </TabsList>
                          </Tabs>
                          <span className="text-xs text-muted-foreground">
                            {t("clientMcpAddDescription")}
                          </span>
                        </Field>
                      ) : (
                        <p className="text-sm text-muted-foreground">
                          {t("clientMcpAddDescription")}
                        </p>
                      )}
                    </div>
                  </TabsContent>
                </Tabs>
              </aside>
            </div>

            <div className="shrink-0 border-t px-4 py-3 sm:px-6">
              <DialogFormFooter
                className="flex-row flex-wrap justify-end"
                onCancel={onClose}
                cancelButtonProps={{ disabled: saving }}
                submitLabel={saving ? t("saving") : t("clientMcpAddSubmit")}
                submitting={saving}
                submitDisabled={!canSubmit}
              />
            </div>
          </form>
        )}
      </DialogContent>
    </Dialog>
  )
}

function docHasName(doc: ClientDocument, name: string): boolean {
  const trimmed = name.trim()
  return trimmed.length > 0 && doc.items.some((item) => item.name === trimmed)
}

/** Minimal TOML rendering for the preview (objects only, no arrays of tables). */
function toToml(value: Record<string, unknown>): string {
  const lines: string[] = []
  for (const [name, entry] of Object.entries(value)) {
    lines.push(`[mcp.mcpServers.${name}]`)
    if (entry && typeof entry === "object") {
      for (const [key, item] of Object.entries(entry as Record<string, unknown>)) {
        lines.push(`${key} = ${tomlScalar(item)}`)
      }
    }
    lines.push("")
  }
  return lines.join("\n").trimEnd()
}

function tomlScalar(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(tomlScalar).join(", ")}]`
  if (value && typeof value === "object") {
    return `{ ${Object.entries(value as Record<string, unknown>)
      .map(([key, item]) => `${key} = ${tomlScalar(item)}`)
      .join(", ")} }`
  }
  if (typeof value === "string") return JSON.stringify(value)
  return String(value)
}
