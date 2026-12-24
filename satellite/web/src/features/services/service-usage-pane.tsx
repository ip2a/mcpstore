import { useState } from "react"
import { useQuery } from "@tanstack/react-query"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table"
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group"
import { RequestDetailDialog } from "@/features/history/history-view"
import { useI18n } from "@/lib/i18n-context"
import { queryKeys } from "@/lib/query-keys"
import {
  getServiceUsageStats,
  getRequestHistory,
  type RequestRecord,
  type ServiceInstance,
  type ToolUsageRow,
} from "@/lib/api"
import { cn } from "@/lib/utils"

type TimeRange = "1h" | "24h" | "7d"

const RANGE_HOURS: Record<TimeRange, number> = { "1h": 1, "24h": 24, "7d": 24 * 7 }

/** Requests rows carry the scope label, not the scope object. */
function recordScope(scope: ServiceInstance["scope"]): string {
  return scope.type === "store" ? "store" : `agent:${scope.agent_id}`
}

/** Success-rate tint: green ≥95%, amber ≥80%, red below. */
function rateClass(row: ToolUsageRow): string {
  const rate = row.calls === 0 ? 1 : 1 - row.errors / row.calls
  if (rate >= 0.95) return "text-emerald-600 dark:text-emerald-500"
  if (rate >= 0.8) return "text-amber-600 dark:text-amber-500"
  return "text-destructive"
}

/** Per-service tool-call usage: ranking, error distribution, failure drill-down. */
export function ServiceUsagePane({
  service,
  onOpenHistory,
}: {
  service: ServiceInstance
  /** Deep link to Traces → history pre-filtered with this service (and tool). */
  onOpenHistory?: (filter: { service?: string; tool?: string; success?: boolean }) => void
}) {
  const { t } = useI18n()
  const [range, setRange] = useState<TimeRange>("24h")
  const [drillTool, setDrillTool] = useState<string | null>(null)
  const [active, setActive] = useState<RequestRecord | null>(null)
  const scope = recordScope(service.scope)

  const stats = useQuery({
    queryKey: queryKeys.serviceUsageStats(service.service_name, scope, RANGE_HOURS[range]),
    queryFn: () => getServiceUsageStats(service.service_name, scope, RANGE_HOURS[range]),
    refetchInterval: 60_000,
  })
  const failures = useQuery({
    queryKey: queryKeys.serviceUsageFailures(service.service_name, drillTool ?? ""),
    queryFn: () =>
      getRequestHistory({
        service: service.service_name,
        tool: drillTool ?? undefined,
        success: false,
        limit: 20,
      }),
    enabled: drillTool != null,
  })

  if (stats.isLoading) {
    return (
      <div className="flex items-center justify-center py-8">
        <Spinner />
      </div>
    )
  }
  const data = stats.data
  if (!data || data.total_calls === 0) {
    return (
      <p className="px-1 py-6 text-sm text-muted-foreground">{t("serviceUsageNoCalls")}</p>
    )
  }
  const errorRate =
    data.total_calls === 0 ? 0 : (data.total_errors / data.total_calls) * 100

  return (
    <div className="flex flex-col gap-4">
      <div className="flex items-center justify-between gap-2">
        <div className="flex flex-wrap items-baseline gap-x-4 gap-y-1 text-sm">
          <span className="font-semibold tabular-nums">
            {data.total_calls} {t("serviceUsageColCalls")}
          </span>
          <span className="tabular-nums text-muted-foreground">
            {data.total_errors} {t("serviceUsageColErrors")} ·{" "}
            {errorRate.toFixed(1)}% {t("errorRate")}
          </span>
          <span className="tabular-nums text-muted-foreground">
            {t("serviceUsageColAvg")} {Math.round(data.avg_ms)}ms
          </span>
        </div>
        <ToggleGroup
          type="single"
          variant="outline"
          size="sm"
          value={range}
          onValueChange={(value) => value && setRange(value as TimeRange)}
        >
          <ToggleGroupItem value="7d" className="px-2.5">
            7d
          </ToggleGroupItem>
          <ToggleGroupItem value="24h" className="px-2.5">
            24h
          </ToggleGroupItem>
          <ToggleGroupItem value="1h" className="px-2.5">
            1h
          </ToggleGroupItem>
        </ToggleGroup>
      </div>

      {data.by_error_code.length > 0 ? (
        <div className="flex flex-wrap items-center gap-1.5">
          {data.by_error_code.map(([code, count]) => (
            <Badge key={code} variant="destructive" className="font-mono text-[10px]">
              {code} × {count}
            </Badge>
          ))}
        </div>
      ) : null}

      <Table className="w-full">
        <TableHeader>
          <TableRow>
            <TableHead>{t("tool")}</TableHead>
            <TableHead className="w-16 text-right">{t("serviceUsageColCalls")}</TableHead>
            <TableHead className="w-16 text-right">{t("serviceUsageColErrors")}</TableHead>
            <TableHead className="w-20 text-right">{t("serviceUsageColAvg")}</TableHead>
            <TableHead className="w-24 text-right">{t("gatewayFlowLastCall")}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {data.by_tool.map((row) => (
            <TableRow
              key={row.tool}
              className={cn(
                "cursor-pointer",
                drillTool === row.tool && "bg-secondary",
              )}
              onClick={() => setDrillTool((prev) => (prev === row.tool ? null : row.tool))}
            >
              <TableCell className="max-w-[14rem] truncate font-mono text-xs font-medium">
                {row.tool}
              </TableCell>
              <TableCell className="text-right tabular-nums">{row.calls}</TableCell>
              <TableCell className={cn("text-right tabular-nums", rateClass(row))}>
                {row.errors}
              </TableCell>
              <TableCell className="text-right text-xs tabular-nums text-muted-foreground">
                {Math.round(row.avg_ms)}ms
              </TableCell>
              <TableCell className="text-right text-xs tabular-nums text-muted-foreground">
                {new Date(row.last_called_at_unix_ms).toLocaleString(undefined, {
                  month: "numeric",
                  day: "numeric",
                  hour: "2-digit",
                  minute: "2-digit",
                  hour12: false,
                })}
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>

      {drillTool != null ? (
        <div className="rounded-md border">
          <div className="flex items-center justify-between gap-2 border-b px-3 py-2">
            <p className="text-xs font-medium text-muted-foreground">
              {t("serviceUsageFailures", { tool: drillTool })}
            </p>
            {onOpenHistory ? (
              <Button
                type="button"
                size="sm"
                variant="link"
                className="h-auto px-0 text-xs"
                onClick={() =>
                  onOpenHistory({ service: service.service_name, tool: drillTool, success: false })
                }
              >
                {t("serviceUsageViewAll")}
              </Button>
            ) : null}
          </div>
          {failures.isLoading ? (
            <div className="flex justify-center py-4">
              <Spinner />
            </div>
          ) : (failures.data?.requests.length ?? 0) === 0 ? (
            <p className="px-3 py-3 text-xs text-muted-foreground">
              {t("serviceUsageNoFailures")}
            </p>
          ) : (
            <div className="max-h-40 overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
              {failures.data!.requests.map((record) => (
                <Button
                  key={record.id}
                  type="button"
                  variant="ghost"
                  className="flex h-auto w-full flex-col items-start gap-0.5 rounded-none px-3 py-2 text-left"
                  onClick={() => setActive(record)}
                >
                  <span className="flex w-full items-center gap-2 text-[11px] text-muted-foreground">
                    <span className="tabular-nums">
                      {new Date(record.started_at_unix_ms).toLocaleString(undefined, {
                        month: "numeric",
                        day: "numeric",
                        hour: "2-digit",
                        minute: "2-digit",
                        second: "2-digit",
                        hour12: false,
                      })}
                    </span>
                    <span className="tabular-nums">{record.duration_ms}ms</span>
                    {record.error_code ? (
                      <Badge variant="destructive" className="font-mono text-[10px]">
                        {record.error_code}
                      </Badge>
                    ) : null}
                  </span>
                  {record.error_summary ? (
                    <span className="line-clamp-1 w-full font-mono text-[11px] text-destructive">
                      {record.error_summary}
                    </span>
                  ) : null}
                </Button>
              ))}
            </div>
          )}
        </div>
      ) : null}

      <RequestDetailDialog
        record={active}
        onOpenChange={(open) => {
          if (!open) setActive(null)
        }}
      />
    </div>
  )
}
