import { useMemo, useState, type FormEvent } from "react"
import { useQueryClient } from "@tanstack/react-query"
import { toast } from "sonner"

import { DIALOG_COMPACT_WIDE_SIZE } from "@/components/shared/dialog-size"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Field, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Textarea } from "@/components/ui/textarea"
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
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState("")

  const section = useMemo(
    () => sections.find((item) => item.scope === sectionScope) ?? sections[0] ?? null,
    [sections, sectionScope],
  )
  const supportsStdio = schema ? schemaSupportsKind(schema, "stdio") : false
  const supportsHttp = schema ? schemaSupportsKind(schema, "http") : false

  const preview = useMemo(() => {
    if (!schema) return ""
    const entry = draftToEntry(schema, kind, draft)
    const wrapped = { [name.trim() || "<name>"]: entry }
    return section?.format === "toml" ? toToml(wrapped) : JSON.stringify(wrapped, null, 2)
  }, [draft, kind, name, schema, section?.format])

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
      <DialogContent className={DIALOG_COMPACT_WIDE_SIZE}>
        <DialogHeader>
          <DialogTitle>{t("clientMcpAddTitle", { client: client.label })}</DialogTitle>
          <DialogDescription>{t("clientMcpAddDescription")}</DialogDescription>
        </DialogHeader>

        {!schema ? (
          <p className="text-sm text-muted-foreground">{t("clientMcpAddNoSchema")}</p>
        ) : (
          <form className="flex flex-col gap-4" onSubmit={onSubmit}>
            {error ? <p className="text-sm text-destructive">{error}</p> : null}

            <div className="grid gap-3 sm:grid-cols-[minmax(0,1fr)_auto] sm:items-end">
              <Field>
                <FieldLabel htmlFor="client-mcp-add-name">{t("name")}</FieldLabel>
                <Input
                  id="client-mcp-add-name"
                  value={name}
                  placeholder={t("clientMcpAddNamePlaceholder")}
                  autoFocus
                  onChange={(event) => setName(event.target.value)}
                />
              </Field>
              <Field className="sm:min-w-[9rem]">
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
              </Field>
            ) : null}

            {kind === "stdio" ? (
              <Field>
                <FieldLabel htmlFor="client-mcp-add-command">{t("clientMcpAddCommand")}</FieldLabel>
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
                <Input
                  id="client-mcp-add-url"
                  value={draft.url}
                  placeholder="https://example.com/mcp"
                  onChange={(event) => update({ url: event.target.value })}
                />
              </Field>
            )}

            <Field>
              <FieldLabel htmlFor="client-mcp-add-env">{t("clientMcpAddEnv")}</FieldLabel>
              <Textarea
                id="client-mcp-add-env"
                rows={2}
                className="font-mono"
                spellCheck={false}
                value={draft.envText}
                placeholder="TOKEN=..."
                onChange={(event) => update({ envText: event.target.value })}
              />
            </Field>

            {kind === "http" ? (
              <Field>
                <FieldLabel htmlFor="client-mcp-add-headers">{t("clientMcpAddHeaders")}</FieldLabel>
                <Textarea
                  id="client-mcp-add-headers"
                  rows={2}
                  className="font-mono"
                  spellCheck={false}
                  value={draft.headersText}
                  placeholder="Authorization: Bearer ..."
                  onChange={(event) => update({ headersText: event.target.value })}
                />
              </Field>
            ) : null}

            <Field>
              <FieldLabel>
                {t("clientMcpAddPreview", { format: section?.format ?? "json" })}
              </FieldLabel>
              <pre className="max-h-56 overflow-auto rounded-md border bg-muted/40 p-3 font-mono text-xs">
                {preview}
              </pre>
            </Field>

            <DialogFooter>
              <Button type="button" variant="outline" disabled={saving} onClick={onClose}>
                {t("cancel")}
              </Button>
              <Button type="submit" disabled={!canSubmit}>
                {saving ? t("saving") : t("clientMcpAddSubmit")}
              </Button>
            </DialogFooter>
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
