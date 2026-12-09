import type { ReactNode } from "react"

import { InfoPanel, InfoRow } from "@/features/settings/settings-section"
import { useI18n } from "@/lib/i18n-context"
import { formatDateTime } from "@/lib/format"
import { findToolStatus, getToolOutputSchema, getToolSchema } from "@/lib/tool-info"
import type { ServiceInstance, ServiceState, ToolInfo } from "@/lib/api"
import { cn } from "@/lib/utils"

function DetailValue({ children, mono = true }: { children: ReactNode; mono?: boolean }) {
  return (
    <span className={cn("[overflow-wrap:anywhere]", mono && "font-mono text-sm")}>{children}</span>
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
      <InfoPanel title={t("tool")}>
        {tool.description ? (
          <InfoRow label={t("description")}>
            <DetailValue mono={false}>{tool.description}</DetailValue>
          </InfoRow>
        ) : null}
        <InfoRow label={t("params")}>
          <DetailValue mono={false}>{`${paramCount} · ${t("schemaFields")}`}</DetailValue>
        </InfoRow>
        <InfoRow label={t("required")}>
          <DetailValue
            mono={false}
          >{`${schema.required?.length || 0} · ${t("mandatory")}`}</DetailValue>
        </InfoRow>
        <InfoRow label={t("output")}>
          <DetailValue mono={false}>{`${outputParamCount} · ${t("schemaFields")}`}</DetailValue>
        </InfoRow>
        <InfoRow label={t("source")}>
          <DetailValue mono={false}>{`${sourceLabel} · ${t("service")}`}</DetailValue>
        </InfoRow>
        {statusReport ? (
          <>
            <InfoRow label={t("health")}>
              <DetailValue mono={false}>
                {t("healthServiceRuntime", { status: statusReport.health || "-" })}
              </DetailValue>
            </InfoRow>
            <InfoRow label={t("toolStatusLabel")}>
              <DetailValue mono={false}>
                {t("toolStatusAvailability", {
                  status: toolStatus?.availability || t("unknown"),
                })}
              </DetailValue>
            </InfoRow>
            <InfoRow label={t("tool")}>
              <DetailValue>{toolStatus?.name || tool.name}</DetailValue>
            </InfoRow>
          </>
        ) : null}
      </InfoPanel>

      <InfoPanel title={t("service")}>
        <InfoRow label="Instance ID">
          <DetailValue>{service.instance_id}</DetailValue>
        </InfoRow>
        <InfoRow label={t("service")}>
          <DetailValue>{service.service_name}</DetailValue>
        </InfoRow>
        <InfoRow label={t("scope")}>
          <DetailValue mono={false}>{scopeLabel}</DetailValue>
        </InfoRow>
        <InfoRow label={t("status")}>
          <DetailValue mono={false}>{service.state.readiness.status}</DetailValue>
        </InfoRow>
        <InfoRow label={t("transport")}>
          <DetailValue>{service.transport}</DetailValue>
        </InfoRow>
        <InfoRow label={t("command")}>
          <DetailValue>{service.command || "—"}</DetailValue>
        </InfoRow>
        {configArgs ? (
          <InfoRow label={t("args")}>
            <DetailValue>{configArgs}</DetailValue>
          </InfoRow>
        ) : null}
        <InfoRow label={t("endpoint")}>
          <DetailValue>{String(service.url || service.command || "—")}</DetailValue>
        </InfoRow>
        <InfoRow label={t("added")}>
          <DetailValue>{formatDateTime(service.added_time)}</DetailValue>
        </InfoRow>
        <InfoRow label={t("toolCount")}>
          <DetailValue mono={false}>{String(service.tools.length)}</DetailValue>
        </InfoRow>
      </InfoPanel>

      {statusReport ? (
        <InfoPanel title={t("runtimeStatus")}>
          <InfoRow label={t("health")}>
            <DetailValue mono={false}>{statusReport.health}</DetailValue>
          </InfoRow>
          <InfoRow label={t("lastCheck")}>
            <DetailValue>{formatDateTime(statusReport.last_observed_at)}</DetailValue>
          </InfoRow>
          <InfoRow label={t("status")}>
            <DetailValue mono={false}>{statusReport.recovery.status}</DetailValue>
          </InfoRow>
          <InfoRow label={t("errorRate")}>
            <DetailValue>{statusReport.health_metrics.error_rate ?? "—"}</DetailValue>
          </InfoRow>
          <InfoRow label={t("latencyP95")}>
            <DetailValue>{statusReport.health_metrics.latency_p95_ms ?? "—"}</DetailValue>
          </InfoRow>
          <InfoRow label={t("latencyP99")}>
            <DetailValue>{statusReport.health_metrics.latency_p99_ms ?? "—"}</DetailValue>
          </InfoRow>
          {toolStatus ? (
            <InfoRow label={t("tool")}>
              <DetailValue>{toolStatus.name}</DetailValue>
            </InfoRow>
          ) : null}
          {statusReport.failure ? (
            <InfoRow label={t("currentError")}>
              <span className="break-words text-destructive">{statusReport.failure.message}</span>
            </InfoRow>
          ) : null}
        </InfoPanel>
      ) : null}
    </div>
  )
}
