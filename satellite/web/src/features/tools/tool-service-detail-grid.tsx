import type { ReactNode } from "react"

import { SettingsRow, SettingsSection } from "@/features/settings/settings-section"
import { useI18n } from "@/lib/i18n-context"
import { formatDateTime } from "@/lib/format"
import { findToolStatus, getToolOutputSchema, getToolSchema } from "@/lib/tool-info"
import type { ServiceInstance, ServiceState, ToolInfo } from "@/lib/api"
import { cn } from "@/lib/utils"

function DetailField({
  label,
  value,
  mono = true,
}: {
  label: string
  value: ReactNode
  mono?: boolean
}) {
  const empty = value == null || value === ""
  const body = empty ? "—" : value
  return (
    <SettingsRow
      title={label}
      description={
        typeof body === "string" && !mono ? (
          body
        ) : (
          <span className={cn("break-words", mono && !empty && "font-mono text-[13px]")}>
            {body}
          </span>
        )
      }
    />
  )
}

export function ToolServiceDetailGrid({
  tool,
  service,
  statusReport,
  sourceLabel,
}: {
  tool: ToolInfo
  service: ServiceInstance
  statusReport?: ServiceState | null
  sourceLabel: string
}) {
  const { t } = useI18n()
  const schema = getToolSchema(tool) as {
    properties?: Record<string, unknown>
    required?: string[]
  }
  const outputSchema = getToolOutputSchema(tool) as {
    properties?: Record<string, unknown>
    required?: string[]
  }
  const paramCount = Object.keys(schema.properties || {}).length
  const outputParamCount = Object.keys(outputSchema.properties || {}).length
  const toolStatus = findToolStatus(tool.name, statusReport)
  const config = service.effective_config
  const configArgs = Array.isArray(config.args) ? config.args.map(String).join(" ") : null
  const scopeLabel =
    service.scope.type === "store" ? t("store") : `${t("agent")} ${service.scope.agent_id}`

  return (
    <div className="flex flex-col gap-6">
      <SettingsSection title={t("tool")}>
        {tool.description ? (
          <DetailField label={t("description")} value={tool.description} mono={false} />
        ) : null}
        <DetailField
          label={t("params")}
          value={`${paramCount} · ${t("schemaFields")}`}
          mono={false}
        />
        <DetailField
          label={t("required")}
          value={`${schema.required?.length || 0} · ${t("mandatory")}`}
          mono={false}
        />
        <DetailField
          label={t("output")}
          value={`${outputParamCount} · ${t("schemaFields")}`}
          mono={false}
        />
        <DetailField label={t("source")} value={`${sourceLabel} · ${t("service")}`} mono={false} />
        {statusReport ? (
          <>
            <DetailField
              label={t("health")}
              value={t("healthServiceRuntime", { status: statusReport.health || "-" })}
              mono={false}
            />
            <DetailField
              label={t("toolStatusLabel")}
              value={t("toolStatusAvailability", {
                status: toolStatus?.availability || t("unknown"),
              })}
              mono={false}
            />
            <DetailField label={t("tool")} value={toolStatus?.name || tool.name} />
          </>
        ) : null}
      </SettingsSection>

      <SettingsSection title={t("service")}>
        <DetailField label="Instance ID" value={service.instance_id} />
        <DetailField label={t("service")} value={service.service_name} />
        <DetailField label={t("scope")} value={scopeLabel} mono={false} />
        <DetailField label={t("status")} value={service.state.readiness.status} mono={false} />
        <DetailField label={t("transport")} value={service.transport} />
        <DetailField label={t("command")} value={service.command || "—"} />
        {configArgs ? <DetailField label={t("args")} value={configArgs} /> : null}
        <DetailField label={t("endpoint")} value={String(service.url || service.command || "—")} />
        <DetailField label={t("added")} value={formatDateTime(service.added_time)} />
        <DetailField label={t("toolCount")} value={String(service.tools.length)} mono={false} />
      </SettingsSection>

      {statusReport ? (
        <SettingsSection title={t("runtimeStatus")}>
          <DetailField label={t("health")} value={statusReport.health} mono={false} />
          <DetailField
            label={t("lastCheck")}
            value={formatDateTime(statusReport.last_observed_at)}
          />
          <DetailField label={t("status")} value={statusReport.recovery.status} mono={false} />
          <DetailField
            label={t("errorRate")}
            value={statusReport.health_metrics.error_rate ?? "—"}
          />
          <DetailField
            label={t("latencyP95")}
            value={statusReport.health_metrics.latency_p95_ms ?? "—"}
          />
          <DetailField
            label={t("latencyP99")}
            value={statusReport.health_metrics.latency_p99_ms ?? "—"}
          />
          {toolStatus ? <DetailField label={t("tool")} value={toolStatus.name} /> : null}
          {statusReport.failure ? (
            <SettingsRow
              title={t("currentError")}
              description={
                <span className="break-words text-destructive">{statusReport.failure.message}</span>
              }
            />
          ) : null}
        </SettingsSection>
      ) : null}
    </div>
  )
}
