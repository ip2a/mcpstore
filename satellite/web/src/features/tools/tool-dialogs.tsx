import { DialogFormFooter } from "@/components/shared/dialog-form"
import { JsonBlock } from "@/components/shared/json-block"
import { ScrollPane } from "@/components/shared/scroll-pane"
import { ToolResultView } from "@/components/shared/tool-result-view"
import { SettingsRow, SettingsSection } from "@/features/settings/settings-section"
import { ToolServiceDetailGrid } from "@/features/tools/tool-service-detail-grid"
import { Dialog, DialogContent, DialogHeader, DialogTitle } from "@/components/ui/dialog"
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
  result: unknown
} | null

export function ToolResultDialog({
  state,
  onOpenChange,
}: {
  state: ToolResultState
  onOpenChange: (open: boolean) => void
}) {
  const { t } = useI18n()

  return (
    <Dialog open={Boolean(state)} onOpenChange={onOpenChange}>
      <DialogContent className="flex max-h-[min(85dvh,720px)] flex-col gap-0 overflow-hidden p-0 sm:max-w-2xl">
        <DialogHeader className="border-b px-4 py-4 sm:px-5">
          <DialogTitle>{state ? t("result") : null}</DialogTitle>
        </DialogHeader>
        <ScrollPane className="min-h-0 flex-1 px-4 py-4 sm:px-5">
          {state ? <ToolResultView result={state.result} /> : null}
        </ScrollPane>
        <div className="border-t px-4 py-3 sm:px-5">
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
      <DialogContent className="flex max-h-[min(85dvh,720px)] flex-col gap-0 overflow-hidden p-0 sm:max-w-3xl">
        <DialogHeader className="border-b px-4 py-4 sm:px-5">
          <DialogTitle className="font-mono">{state?.tool.name}</DialogTitle>
        </DialogHeader>
        <div className="min-h-0 overflow-auto px-4 py-4 sm:px-5">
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
        <div className="border-t px-4 py-3 sm:px-5">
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
