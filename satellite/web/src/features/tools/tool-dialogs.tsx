import { type ReactNode, useMemo } from "react"

import { DefaultToolIcon } from "@/components/shared/default-tool-icon"
import { DialogFormFooter } from "@/components/shared/dialog-form"
import {
  DIALOG_CONTENT_SIZE,
  DIALOG_DETAIL_ASIDE,
  DIALOG_DETAIL_GRID,
  DIALOG_DETAIL_RAIL,
  DIALOG_SIZE,
} from "@/components/shared/dialog-size"
import { JsonBlock } from "@/components/shared/json-block"
import { McpIcon } from "@/components/shared/mcp-icon"
import { SettingsRow, SettingsSection } from "@/features/settings/settings-section"
import { ToolServiceDetailGrid } from "@/features/tools/tool-service-detail-grid"
import {
  CodeBlock,
  CodeBlockActions,
  CodeBlockBody,
  CodeBlockCopyButton,
  CodeBlockHeader,
  CodeBlockJson,
} from "@/components/ui/code-block"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { useI18n } from "@/lib/i18n-context"
import type { ServiceInstance, ServiceState, ToolInfo } from "@/lib/api"
import {
  formatSchemaDefaultValue,
  getSchemaFieldSubtitle,
  getToolAnnotations,
  getToolMeta,
  getToolOutputSchema,
  getToolSchema,
  hasJsonContent,
  resolveSchemaFieldType,
} from "@/lib/tool-info"
import { cn } from "@/lib/utils"

export type ToolDialogState = {
  tool: ToolInfo
  service: ServiceInstance
  sourceLabel: string
  initialArgs?: Record<string, unknown>
  onRun: (args: Record<string, unknown>) => Promise<unknown>
} | null

export type ToolDetailState = {
  tool: ToolInfo
  service: ServiceInstance
  sourceLabel: string
  onRun?: (args: Record<string, unknown>) => Promise<unknown>
  statusReport?: ServiceState | null
} | null

export type ToolResultState = {
  tool: ToolInfo
  sourceLabel: string
  args: Record<string, unknown>
  result: unknown
} | null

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

function prettyJson(value: unknown): string {
  try {
    return JSON.stringify(value ?? {}, null, 2) ?? "{}"
  } catch {
    return String(value)
  }
}

function ResultPayloadPane({ text, emptyLabel }: { text: string; emptyLabel: string }) {
  const display = text.trim() ? text : emptyLabel

  return (
    <CodeBlock
      variant="response"
      className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-lg border-0 bg-[#1d1e22] p-0.5 text-white shadow-[0_4px_30px_rgba(0,0,0,0.5)]"
    >
      <CodeBlockHeader
        variant="response"
        className="shrink-0 border-0 bg-transparent px-2.5 py-2.5 text-[#d4d4d4]"
      >
        <span className="text-xs uppercase tracking-wide text-[#d4d4d4]/50">JSON</span>
        <CodeBlockActions>
          <CodeBlockCopyButton
            value={display}
            className="text-[#d4d4d4] hover:bg-[#6e7281] hover:text-white"
          />
        </CodeBlockActions>
      </CodeBlockHeader>
      <CodeBlockBody variant="response" fill bare className="bg-transparent p-0 text-white">
        <div className="min-h-0 flex-1 overflow-auto px-2.5 pb-2.5 font-mono text-sm leading-relaxed text-[#b6cea8] whitespace-pre-wrap [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
          <CodeBlockJson text={display} theme="dark" />
        </div>
      </CodeBlockBody>
    </CodeBlock>
  )
}

export function ToolResultDialog({
  state,
  onOpenChange,
}: {
  state: ToolResultState
  onOpenChange: (open: boolean) => void
}) {
  const { t } = useI18n()
  const toolName = state?.tool.title?.trim() || state?.tool.name || ""
  const resultText = useMemo(() => (state ? prettyJson(state.result) : ""), [state])
  const argsText = useMemo(() => (state ? prettyJson(state.args) : ""), [state])

  return (
    <Dialog open={Boolean(state)} onOpenChange={onOpenChange}>
      <DialogContent className={DIALOG_SIZE}>
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[560px]:px-5">
          <DialogTitle className="truncate font-mono">{toolName || t("result")}</DialogTitle>
          <DialogDescription className="sr-only">{t("result")}</DialogDescription>
        </DialogHeader>

        {state ? (
          <div className={DIALOG_DETAIL_GRID}>
            <QuietScroll className={DIALOG_DETAIL_RAIL}>
              <div className="m-auto flex w-full min-w-0 flex-col items-center gap-3 rounded-lg text-center">
                <span
                  aria-hidden
                  className="flex size-16 shrink-0 items-center justify-center text-muted-foreground"
                >
                  <McpIcon
                    icons={state.tool.icons}
                    fallback={<DefaultToolIcon className="size-16" />}
                    className="size-16"
                  />
                </span>
                <div className="min-w-0 w-full">
                  <p className="truncate font-mono text-base font-semibold">{toolName}</p>
                  <p className="mt-1 truncate text-xs text-muted-foreground">{state.sourceLabel}</p>
                </div>
              </div>
            </QuietScroll>

            <aside className={DIALOG_DETAIL_ASIDE}>
              <Tabs
                key={`${state.tool.name}:${argsText}`}
                defaultValue="result"
                className="flex min-h-0 flex-1 flex-col gap-3 @min-[560px]:gap-4"
              >
                <TabsList
                  variant="line"
                  className="h-9 w-fit max-w-full shrink-0 justify-start overflow-x-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden"
                >
                  <TabsTrigger value="result" className="flex-none">
                    {t("result")}
                  </TabsTrigger>
                  <TabsTrigger value="args" className="flex-none">
                    {t("gatewayDetailArgs")}
                  </TabsTrigger>
                </TabsList>

                <TabsContent
                  value="result"
                  className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  <ResultPayloadPane text={resultText} emptyLabel={t("toolResultEmpty")} />
                </TabsContent>
                <TabsContent
                  value="args"
                  className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  <ResultPayloadPane text={argsText} emptyLabel="{}" />
                </TabsContent>
              </Tabs>
            </aside>
          </div>
        ) : null}

        <div className="shrink-0 border-t px-5 py-3.5">
          <DialogFormFooter
            cancelLabel={t("close")}
            onCancel={() => onOpenChange(false)}
            submitButtonProps={{ className: "hidden" }}
            submitLabel={t("close")}
          />
        </div>
      </DialogContent>
    </Dialog>
  )
}

export function ToolDetailDialog({
  state,
  onOpenChange,
  onRun,
}: {
  state: ToolDetailState
  onOpenChange: (open: boolean) => void
  onRun: (state: NonNullable<ToolDetailState>) => void
}) {
  const { t } = useI18n()

  return (
    <Dialog open={Boolean(state)} onOpenChange={onOpenChange}>
      <DialogContent className={DIALOG_CONTENT_SIZE}>
        <DialogHeader className="shrink-0 border-b px-6 py-4">
          <DialogTitle className="font-mono">{state?.tool.name}</DialogTitle>
        </DialogHeader>
        <div className="min-h-0 flex-1 overflow-auto px-6 py-4">
          {state?.service ? (
            <div className="flex flex-col gap-6">
              <ToolServiceDetailGrid
                tool={state.tool}
                service={state.service}
                statusReport={state.statusReport}
                sourceLabel={state.sourceLabel}
              />
              <ToolDetailCards tool={state.tool} />
            </div>
          ) : state ? (
            <div className="flex flex-col gap-6">
              {state.tool.description ? (
                <SettingsSection title={t("tool")}>
                  <SettingsRow title={t("description")} description={state.tool.description} />
                </SettingsSection>
              ) : null}
              <SettingsSection title={t("paramSchema")}>
                <div className="px-4 py-3.5">
                  <JsonBlock value={getToolSchema(state.tool)} />
                </div>
              </SettingsSection>
              <ToolDetailCards tool={state.tool} />
            </div>
          ) : null}
        </div>
        <div className="shrink-0 border-t px-6 py-3.5">
          <DialogFormFooter
            cancelLabel={t("close")}
            onCancel={() => onOpenChange(false)}
            submitButtonProps={{
              className: state?.onRun ? undefined : "hidden",
              type: "button",
              onClick: () => state && onRun(state),
            }}
            submitLabel={t("run")}
          />
        </div>
      </DialogContent>
    </Dialog>
  )
}

function ToolDetailCards({ tool }: { tool: ToolInfo }) {
  const { t } = useI18n()
  const outputSchema = getToolOutputSchema(tool) as {
    properties?: Record<string, Record<string, unknown>>
    required?: string[]
  }
  const fields = Object.entries(outputSchema.properties || {}).sort(([a], [b]) =>
    a.localeCompare(b),
  )

  return (
    <>
      <SettingsSection title={t("outputParams")}>
        {fields.length ? (
          fields.map(([name, field]) => {
            const detail = [
              resolveSchemaFieldType(field),
              outputSchema.required?.includes(name) ? t("required") : t("optional"),
              field.default !== undefined
                ? `${t("defaultValue")} ${formatSchemaDefaultValue(field.default)}`
                : null,
              getSchemaFieldSubtitle(field),
            ]
              .filter(Boolean)
              .join(" · ")
            return <SettingsRow key={name} title={name} description={detail} />
          })
        ) : (
          <p className="px-4 py-3.5 text-xs text-muted-foreground">{t("noOutputSchema")}</p>
        )}
      </SettingsSection>
      <JsonRecordSection title={t("annotations")} value={getToolAnnotations(tool)} />
      <JsonRecordSection title={t("meta")} value={getToolMeta(tool)} />
    </>
  )
}

function JsonRecordSection({ title, value }: { title: string; value: unknown }) {
  if (!hasJsonContent(value)) return null
  const record =
    typeof value === "object" && value !== null && !Array.isArray(value)
      ? (value as Record<string, unknown>)
      : null
  const flat =
    record &&
    Object.values(record).every(
      (item) => item == null || ["string", "number", "boolean"].includes(typeof item),
    )

  return (
    <SettingsSection title={title}>
      {flat && record ? (
        Object.entries(record).map(([key, item]) => (
          <SettingsRow key={key} title={key} description={item == null ? "—" : String(item)} />
        ))
      ) : (
        <div className="px-4 py-3.5">
          <JsonBlock value={value} />
        </div>
      )}
    </SettingsSection>
  )
}
