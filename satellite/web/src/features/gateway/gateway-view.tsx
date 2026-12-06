import { useEffect, useRef, useState, type ReactNode } from "react"
import {
  AlertCircleIcon,
  CheckIcon,
  CircleIcon,
  SettingsIcon,
  TerminalIcon,
  XIcon,
} from "lucide-react"
import { toast } from "sonner"

import { DefaultServiceIcon } from "@/components/shared/default-service-icon"
import { MarkIcon } from "@/components/shared/mark-icon"
import { PanelCard } from "@/components/shared/panel-card"
import { WorkspacePageHeader } from "@/components/shared/workspace-page-header"
import {
  WORKSPACE_LIST_INSET_CLASSNAME,
  WORKSPACE_PANEL_CLASSNAME,
  WORKSPACE_TABS_CLASSNAME,
  WORKSPACE_TOOLBAR_CLASSNAME,
} from "@/components/shared/workspace-toolbar"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import {
  useClientsQuery,
  useGatewayStatusQuery,
  useWiredClientsQuery,
} from "@/features/clients/queries"
import { useSettingsMetaQuery, useUpdateSettingsMutation } from "@/features/settings/queries"
import {
  isGatewayRequestActive,
  useGatewayRequestFlow,
} from "@/features/gateway/use-gateway-request-flow"
import { appApiUrl } from "@/lib/api/client"
import { useI18n } from "@/lib/i18n-context"
import {
  startMcpHub,
  stopMcpHub,
  type GatewayBoot,
  type GatewayRequestRecord,
  type McpHubOptions,
  type WiredEntry,
} from "@/lib/api"
import { cn } from "@/lib/utils"

const DEFAULT_LAUNCH_OPTIONS: McpHubOptions = {
  transport: "streamable-http",
  scope: "store",
  host: "127.0.0.1",
  path: "/mcp",
}

export function GatewayView({
  onOpenAgents,
  onOpenScope,
}: {
  onOpenAgents?: () => void
  onOpenScope?: (scopeId: string) => void
} = {}) {
  const { t } = useI18n()
  const status = useGatewayStatusQuery()
  const clients = useClientsQuery()
  const wired = useWiredClientsQuery()
  const records = useGatewayRequestFlow()
  const latest = records.at(-1) ?? null
  const meta = useSettingsMetaQuery()
  const updateSettings = useUpdateSettingsMutation()
  const [busy, setBusy] = useState<"start" | "stop" | null>(null)
  const [settingsOpen, setSettingsOpen] = useState(false)
  const [launchOptions, setLaunchOptions] = useState<McpHubOptions>(DEFAULT_LAUNCH_OPTIONS)
  const [selectedCallId, setSelectedCallId] = useState<string | null>(null)
  const boot = status.data?.boot
  const starting = status.data?.starting === true
  const failed = boot?.phase === "failed" && !starting && status.data?.running !== true
  const bootNoticePending = useRef(false)

  const wiredLabels = (clients.data ?? [])
    .filter((client) => client.wired)
    .map((client) => client.label)
  const labelById = new Map((clients.data ?? []).map((client) => [client.id, client.label]))
  const recent = [...records].slice(-5)
  const selected =
    (selectedCallId ? records.find((record) => record.call_id === selectedCallId) : null) ?? latest
  const followingLatest = !selectedCallId || selected?.call_id === latest?.call_id

  const defaultPort = meta.data?.settings?.gateway?.port
  useEffect(() => {
    if (defaultPort) {
      setLaunchOptions((prev) => (prev.port ? prev : { ...prev, port: defaultPort }))
    }
  }, [defaultPort])

  useEffect(() => {
    if (starting) {
      bootNoticePending.current = true
      return
    }
    if (!bootNoticePending.current) return
    if (status.data?.running) {
      toast.success(t("gatewayStarted"))
    } else if (failed) {
      toast.error(boot?.error || t("gatewayBootFailed"))
    }
    bootNoticePending.current = false
  }, [starting, status.data?.running, failed, boot?.error, t])

  async function handleStart(options: McpHubOptions, persistPort: boolean) {
    setBusy("start")
    try {
      await startMcpHub(options)
      bootNoticePending.current = true
      if (persistPort && options.port) {
        await updateSettings.mutateAsync({ gateway: { port: options.port } })
        await meta.refetch()
      }
      await status.refetch()
      setSettingsOpen(false)
    } catch (error) {
      toast.error(error instanceof Error ? error.message : String(error))
    } finally {
      setBusy(null)
    }
  }

  async function handleStop() {
    setBusy("stop")
    const toastId = toast.loading(t("gatewayStopping"))
    try {
      await stopMcpHub()
      await status.refetch()
      toast.success(t("gatewayStopped"), { id: toastId })
    } catch (error) {
      toast.error(error instanceof Error ? error.message : String(error), { id: toastId })
    } finally {
      setBusy(null)
    }
  }

  return (
    <>
      <WorkspacePageHeader
        title={<h1 className="text-lg font-semibold">{t("gatewayWorkspaceTitle")}</h1>}
        subtitle={t("gatewayWorkspaceDescription", { count: wiredLabels.length })}
      />

      <LaunchSettingsDialog
        busy={busy !== null || starting}
        onOpenChange={setSettingsOpen}
        onStart={handleStart}
        open={settingsOpen}
        options={launchOptions}
        setOptions={setLaunchOptions}
      />

      <PanelCard className={WORKSPACE_PANEL_CLASSNAME}>
        <div className={WORKSPACE_TABS_CLASSNAME}>
          <div className={WORKSPACE_TOOLBAR_CLASSNAME}>
            <p className="min-w-0 flex-1 text-sm text-muted-foreground">
              {t("gatewayFlowOverviewBlurb")}
            </p>
            <div className="ml-auto flex min-w-0 shrink-0 flex-wrap items-center justify-end gap-2">
              {status.data?.running ? (
                <Badge variant="default">{t("homeRunning")}</Badge>
              ) : starting ? (
                <Badge variant="secondary">{t("gatewayStarting")}</Badge>
              ) : (
                <Badge variant="destructive">
                  {failed ? t("gatewayBootFailed") : t("gatewayStopped")}
                </Badge>
              )}
              <Button
                disabled={busy !== null || starting}
                size="sm"
                variant="outline"
                onClick={() => setSettingsOpen(true)}
              >
                <SettingsIcon data-icon="inline-start" />
                {t("gatewaySettings")}
              </Button>
              {status.data?.running || starting ? (
                <Button disabled={busy !== null} size="sm" variant="outline" onClick={handleStop}>
                  {busy === "stop" ? <Spinner data-icon="inline-start" /> : null}
                  {busy === "stop" ? t("gatewayStopping") : t("gatewayStop")}
                </Button>
              ) : (
                <Button
                  disabled={busy !== null}
                  size="sm"
                  onClick={() => handleStart(launchOptions, false)}
                >
                  {busy === "start" ? <Spinner data-icon="inline-start" /> : null}
                  {busy === "start" ? t("gatewayStarting") : t("gatewayStart")}
                </Button>
              )}
            </div>
          </div>

          {starting || failed ? <GatewayBootProgress boot={boot} failed={failed} /> : null}

          <div
            className={cn(
              WORKSPACE_LIST_INSET_CLASSNAME,
              "flex min-h-0 flex-1 flex-col gap-3 overflow-hidden",
            )}
          >
            <CallFlowDiagram
              followingLatest={followingLatest}
              labelById={labelById}
              onOpenAgents={onOpenAgents}
              onOpenScope={onOpenScope}
              onSelectCall={(callId) => setSelectedCallId(callId)}
              onSelectLatest={() => setSelectedCallId(null)}
              recent={recent}
              selectedCallId={selected?.call_id ?? null}
              wired={wired.data ?? []}
            />

            <div className="shrink-0 border-t border-border/50" />

            <div className="flex min-h-0 flex-1 flex-col gap-2 overflow-hidden py-1">
              <div className="shrink-0 space-y-0.5">
                <h3 className="text-base font-semibold">{t("gatewayFlowLatestTitle")}</h3>
                <p className="line-clamp-2 text-sm text-muted-foreground">
                  {latestCallSubtitle(
                    selected,
                    selected?.caller ? labelById.get(selected.caller) : undefined,
                    t,
                  )}
                </p>
              </div>
              <div className="min-h-0 flex-1 overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
                <LatestCallNarrative
                  callerLabel={selected?.caller ? labelById.get(selected.caller) : undefined}
                  record={selected}
                />
              </div>
            </div>
          </div>
        </div>
      </PanelCard>
    </>
  )
}

const BOOT_STEP_LABEL_KEYS = ["gatewayBootSpawn", "gatewayBootMounts", "gatewayBootReady"] as const
const BOOT_STEP_INDEX = {
  spawning: 0,
  mounting: 1,
  binding: 2,
  ready: 2,
  failed: 0,
} as const

function GatewayBootProgress({ boot, failed }: { boot?: GatewayBoot | null; failed: boolean }) {
  const { t } = useI18n()
  if (failed) {
    return (
      <Alert
        variant="destructive"
        className="shrink-0 rounded-none border-x-0 border-t-0 px-4 py-2"
      >
        <AlertCircleIcon />
        <AlertTitle>{t("gatewayBootFailed")}</AlertTitle>
        <AlertDescription className="line-clamp-2">
          {boot?.error || t("gatewayBootFailedDescription")}
        </AlertDescription>
      </Alert>
    )
  }
  if (!boot) {
    return (
      <div
        role="status"
        aria-live="polite"
        className="flex shrink-0 items-center gap-2 border-b bg-muted/20 px-4 py-2 text-xs"
      >
        <Spinner />
        {t("gatewayStarting")}
      </div>
    )
  }
  const currentStep = BOOT_STEP_INDEX[boot.phase]
  return (
    <div
      role="status"
      aria-live="polite"
      className="flex shrink-0 flex-wrap items-center gap-x-4 gap-y-2 border-b bg-muted/20 px-4 py-2 text-xs"
    >
      {BOOT_STEP_LABEL_KEYS.map((labelKey, index) => (
        <span
          key={labelKey}
          className={cn(
            "flex items-center gap-2",
            index === currentStep
              ? "text-foreground"
              : index < currentStep
                ? "text-muted-foreground"
                : "text-muted-foreground/50",
          )}
        >
          {index < currentStep ? (
            <CheckIcon className="size-3.5" />
          ) : index === currentStep ? (
            <Spinner />
          ) : (
            <CircleIcon className="size-3.5" />
          )}
          <span>{t(labelKey)}</span>
        </span>
      ))}
      {boot.message ? (
        <span className="max-w-48 truncate font-mono text-muted-foreground" title={boot.message}>
          {boot.message}
        </span>
      ) : null}
    </div>
  )
}

/** Launch settings form: transport/host/port/path/scope, with optional port saved as the next default. */
function LaunchSettingsDialog({
  busy,
  onOpenChange,
  onStart,
  open,
  options,
  setOptions,
}: {
  busy: boolean
  onOpenChange: (open: boolean) => void
  onStart: (options: McpHubOptions, persistPort: boolean) => void
  open: boolean
  options: McpHubOptions
  setOptions: (update: (prev: McpHubOptions) => McpHubOptions) => void
}) {
  const { t } = useI18n()
  const [persistPort, setPersistPort] = useState(true)
  const isHttp = options.transport === "streamable-http"

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[min(85vh,720px)] overflow-y-auto sm:max-w-md">
        <DialogHeader>
          <DialogTitle>{t("gatewaySettings")}</DialogTitle>
        </DialogHeader>
        <div className="flex flex-col gap-4">
          <div className="flex flex-col gap-1.5">
            <Label>{t("gatewayTransport")}</Label>
            <Select
              value={options.transport}
              onValueChange={(value) =>
                setOptions((prev) => ({
                  ...prev,
                  transport: value as McpHubOptions["transport"],
                }))
              }
            >
              <SelectTrigger className="w-full">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="streamable-http">streamable-http</SelectItem>
                <SelectItem value="stdio">stdio</SelectItem>
              </SelectContent>
            </Select>
          </div>

          <div className="flex flex-col gap-1.5">
            <Label>{t("gatewayScope")}</Label>
            <Select
              value={options.scope ?? "store"}
              onValueChange={(value) =>
                setOptions((prev) => ({ ...prev, scope: value as "store" | "agent" }))
              }
            >
              <SelectTrigger className="w-full">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="store">{t("gatewayScopeStore")}</SelectItem>
                <SelectItem value="agent">{t("gatewayScopeAgent")}</SelectItem>
              </SelectContent>
            </Select>
          </div>

          {options.scope === "agent" ? (
            <div className="flex flex-col gap-1.5">
              <Label>{t("gatewayAgentId")}</Label>
              <Input
                value={options.agentId ?? ""}
                onChange={(event) =>
                  setOptions((prev) => ({ ...prev, agentId: event.target.value }))
                }
                placeholder="agent-id"
              />
            </div>
          ) : null}

          {isHttp ? (
            <>
              <div className="grid grid-cols-2 gap-3">
                <div className="flex flex-col gap-1.5">
                  <Label>{t("gatewayHost")}</Label>
                  <Input
                    value={options.host ?? ""}
                    onChange={(event) =>
                      setOptions((prev) => ({ ...prev, host: event.target.value }))
                    }
                    placeholder="127.0.0.1"
                  />
                </div>
                <div className="flex flex-col gap-1.5">
                  <Label>{t("gatewayPort")}</Label>
                  <Input
                    type="number"
                    min={1}
                    max={65535}
                    value={options.port ?? ""}
                    onChange={(event) =>
                      setOptions((prev) => ({
                        ...prev,
                        port: event.target.value ? Number(event.target.value) : undefined,
                      }))
                    }
                    placeholder="1230"
                  />
                </div>
              </div>
              <div className="flex flex-col gap-1.5">
                <Label>{t("gatewayPath")}</Label>
                <Input
                  value={options.path ?? ""}
                  onChange={(event) =>
                    setOptions((prev) => ({ ...prev, path: event.target.value }))
                  }
                  placeholder="/mcp"
                />
              </div>
              <div className="flex items-center justify-between gap-2 rounded-md border border-dashed px-3 py-2">
                <Label htmlFor="gateway-persist-port" className="text-sm font-normal">
                  {t("gatewayPersistPort")}
                </Label>
                <Switch
                  id="gateway-persist-port"
                  checked={persistPort}
                  onCheckedChange={setPersistPort}
                />
              </div>
            </>
          ) : null}

          <div className="flex flex-col gap-1.5">
            <Label>{t("gatewayInstanceId")}</Label>
            <Input
              value={options.instanceId ?? ""}
              onChange={(event) =>
                setOptions((prev) => ({ ...prev, instanceId: event.target.value || undefined }))
              }
              placeholder={t("gatewayInstanceIdPlaceholder")}
            />
          </div>

          <div className="flex flex-col gap-1.5">
            <Label>{t("gatewaySessionKey")}</Label>
            <Input
              value={options.sessionKey ?? ""}
              onChange={(event) =>
                setOptions((prev) => ({ ...prev, sessionKey: event.target.value || undefined }))
              }
              placeholder={t("gatewaySessionKeyPlaceholder")}
            />
          </div>

          {/*
            Management-tool expose toggles used to live here. That capability is NOT
            part of the gateway: it belongs to a future standalone "mcpstore management
            MCP" (Settings → Management MCP). Do not re-attach expose flags to hub start.
          */}
        </div>
        <DialogFooter>
          <Button disabled={busy} onClick={() => onStart(options, isHttp && persistPort)}>
            {busy ? <Spinner data-icon="inline-start" /> : null}
            {busy ? t("gatewayStarting") : t("gatewayStart")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/** Session-log line roles (prefix glyph + color only; copy unchanged). */
type NarrativeKind = "muted" | "emphasis" | "ok" | "error" | "detail"

const NARRATIVE_PREFIX: Record<NarrativeKind, { glyph: string; className: string }> = {
  muted: { glyph: "·", className: "text-muted-foreground" },
  detail: { glyph: "│", className: "text-muted-foreground" },
  emphasis: { glyph: "→", className: "text-sky-600 dark:text-sky-400" },
  ok: { glyph: "✓", className: "text-emerald-600 dark:text-emerald-400" },
  error: { glyph: "✗", className: "text-destructive" },
}

function TimingBreakdown({ record }: { record: GatewayRequestRecord }) {
  const { t } = useI18n()
  const done = !isGatewayRequestActive(record)
  const points = [
    {
      key: "routing",
      label: t("gatewayFlowTimingRouting"),
      value: record.routing_ms,
      color: "bg-sky-500",
    },
    {
      key: "request-write",
      label: t("gatewayFlowTimingRequestWrite"),
      value: record.request_write_ms,
      color: "bg-amber-600",
    },
    {
      key: "first-byte",
      label: t("gatewayFlowTimingFirstByte"),
      value: record.first_byte_ms,
      color: "bg-muted-foreground/50",
    },
    {
      key: "response-read",
      label: t("gatewayFlowTimingResponseRead"),
      value: record.response_read_ms,
      color: "bg-muted-foreground/30",
    },
  ] as const
  const segments = [
    { point: points[0], start: 0, end: record.routing_ms },
    { point: points[1], start: record.routing_ms, end: record.request_write_ms },
    { point: points[2], start: record.request_write_ms, end: record.first_byte_ms },
    { point: points[3], start: record.first_byte_ms, end: record.response_read_ms },
  ].flatMap(({ point, start, end }) => {
    if (start == null || end == null || end < start) return []
    return [{ ...point, start, ms: end - start }]
  })
  const scaleMs = Math.max(
    1,
    ...points.map((point) => point.value ?? 0),
    done ? record.duration_ms : 0,
  )
  const hasTiming = done || points.some((point) => point.value != null)

  return (
    <details className="group border-t border-border/60 pt-2 open:pb-0">
      <summary className="flex cursor-pointer list-none items-center gap-2 text-[11px] text-muted-foreground marker:content-none [&::-webkit-details-marker]:hidden">
        <span aria-hidden className="text-muted-foreground/70 transition-transform group-open:rotate-90">
          ▸
        </span>
        <span>{t("gatewayFlowTimingTitle")}</span>
      </summary>
      <div className="mt-2 flex flex-col gap-2 pl-4">
        {!hasTiming ? (
          <span className="text-[11px] text-muted-foreground">{t("gatewayFlowTimingEmpty")}</span>
        ) : (
          <>
            {segments.length > 0 ? (
              <>
                <div className="relative h-1.5 w-full overflow-hidden rounded-sm bg-muted">
                  {segments.map((segment) => (
                    <div
                      key={segment.key}
                      className={cn("absolute h-full", segment.color)}
                      style={{
                        left: `${(segment.start / scaleMs) * 100}%`,
                        width: `${(segment.ms / scaleMs) * 100}%`,
                      }}
                      title={`${segment.label} ${t("gatewayFlowTimingMs", { ms: segment.ms })}`}
                    />
                  ))}
                </div>
                <div className="flex flex-col gap-0.5 text-[11px] text-muted-foreground">
                  {segments.map((segment) => (
                    <div key={segment.key} className="flex items-baseline gap-2">
                      <span
                        className={cn("mt-1 size-1.5 shrink-0 rounded-sm", segment.color)}
                        aria-hidden
                      />
                      <span className="min-w-0 truncate">{segment.label}</span>
                      <span className="ml-auto shrink-0 tabular-nums text-muted-foreground/80">
                        {t("gatewayFlowTimingMs", { ms: segment.ms })}
                      </span>
                    </div>
                  ))}
                </div>
              </>
            ) : null}
            <div className="flex flex-col gap-0.5 border-t border-border/50 pt-1.5 text-[11px] text-muted-foreground">
              {points.map((point) => (
                <div key={point.key} className="flex gap-2">
                  <span className="min-w-0 flex-1 truncate">
                    {point.value == null
                      ? t("gatewayFlowTimingPointMissing", { label: point.label })
                      : t("gatewayFlowTimingPointMs", { label: point.label, ms: point.value })}
                  </span>
                </div>
              ))}
              {done ? (
                <div className="flex gap-2 text-foreground/80">
                  <span className="min-w-0 flex-1 truncate">
                    {t("gatewayFlowTimingPointMs", {
                      label: t("gatewayFlowTimingTotal"),
                      ms: record.duration_ms,
                    })}
                  </span>
                </div>
              ) : null}
            </div>
          </>
        )}
      </div>
    </details>
  )
}

const NARRATIVE_KIND_LABEL_KEYS = {
  tool: "gatewayCallKindTool",
  prompt: "gatewayCallKindPrompt",
  resource: "gatewayCallKindResource",
} as const

type TranslateFn = (key: string, vars?: Record<string, string | number | null | undefined>) => string

/** Subtitle mirrors the full narrative beats (request → route → mapping → result). */
function latestCallSubtitle(
  record: GatewayRequestRecord | null,
  callerLabel: string | undefined,
  t: TranslateFn,
): string {
  if (!record) return t("gatewayFlowLatestEmpty")
  return buildNarrativeSteps(record, callerLabel, t)
    .map((step) => step.text)
    .join(" · ")
}

function buildNarrativeSteps(
  record: GatewayRequestRecord,
  callerLabel: string | undefined,
  t: TranslateFn,
): { key: string; kind: NarrativeKind; text: string }[] {
  const caller = record.caller ? (callerLabel ?? record.caller) : t("gatewayCallDirect")
  const steps: { key: string; kind: NarrativeKind; text: string }[] = [
    {
      key: "request",
      kind: "muted",
      text: t("gatewayFlowNarrativeRequest", {
        caller,
        kind: t(NARRATIVE_KIND_LABEL_KEYS[record.kind]),
        name: record.name,
      }),
    },
  ]

  if (record.phase === "routing") {
    steps.push({
      key: "route",
      kind: "emphasis",
      text: t("gatewayFlowNarrativeRouting", { name: record.name }),
    })
  } else if (record.upstream_name !== null) {
    steps.push({
      key: "route",
      kind: "emphasis",
      text: t("gatewayFlowNarrativeRouted", {
        service: record.service_name,
        upstream: record.upstream_name,
      }),
    })
    const mappingKey = record.namespace_applied
      ? record.name_mapped
        ? "gatewayFlowNarrativeNamespaceAndMapping"
        : "gatewayFlowNarrativeNamespace"
      : record.name_mapped
        ? "gatewayFlowNarrativeNameMapped"
        : "gatewayFlowNarrativePassThrough"
    steps.push({
      key: "mapping",
      kind: record.namespace_applied || record.name_mapped ? "detail" : "muted",
      text: t(mappingKey, { name: record.name, upstream: record.upstream_name }),
    })
  } else {
    steps.push({
      key: "route",
      kind: record.phase === "failed" ? "error" : "detail",
      text: t(
        record.phase === "failed"
          ? "gatewayFlowNarrativeRouteFailed"
          : "gatewayFlowNarrativeRouteMissing",
      ),
    })
  }

  if (record.phase === "routing") {
    steps.push({
      key: "result",
      kind: "muted",
      text: t("gatewayFlowNarrativeCallWaiting"),
    })
  } else if (record.phase === "calling_upstream") {
    steps.push({
      key: "result",
      kind: "emphasis",
      text: t("gatewayFlowNarrativeCalling"),
    })
  } else if (record.phase === "succeeded") {
    steps.push({
      key: "result",
      kind: "ok",
      text: t("gatewayFlowNarrativeSucceeded", { ms: record.duration_ms }),
    })
  } else if (record.upstream_name === null) {
    steps.push({
      key: "result",
      kind: "muted",
      text: t("gatewayFlowNarrativeNotCalled"),
    })
  } else {
    steps.push({
      key: "result",
      kind: "error",
      text: t("gatewayFlowNarrativeFailed", { ms: record.duration_ms }),
    })
  }

  return steps
}

function LatestCallNarrative({
  callerLabel,
  record,
}: {
  callerLabel?: string
  record: GatewayRequestRecord | null
}) {
  const { t } = useI18n()
  if (!record) {
    return (
      <div className="flex h-full min-h-[7rem] items-center justify-center rounded-lg border border-dashed border-border bg-muted/30 px-4" />
    )
  }

  const steps = buildNarrativeSteps(record, callerLabel, t)

  return (
    <div className="flex h-full min-h-0 flex-col overflow-hidden rounded-lg border border-border bg-muted/30 text-foreground">
      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-2.5 font-mono text-[12px] leading-relaxed [scrollbar-width:none] [&::-webkit-scrollbar]:hidden">
        <ul className="flex flex-col gap-1">
          {steps.map((step) => {
            const prefix = NARRATIVE_PREFIX[step.kind]
            return (
              <li key={step.key} className="flex items-start gap-2.5">
                <span
                  aria-hidden
                  className={cn("w-3 shrink-0 select-none text-center", prefix.className)}
                >
                  {prefix.glyph}
                </span>
                <span
                  className={cn(
                    "min-w-0 break-words text-foreground/80",
                    step.kind === "ok" && "text-emerald-700 dark:text-emerald-400",
                    step.kind === "error" && "text-destructive",
                    step.kind === "emphasis" && "text-foreground",
                    step.kind === "muted" && "text-muted-foreground",
                  )}
                >
                  {step.text}
                </span>
              </li>
            )
          })}
          {record.error ? (
            <li className="flex items-start gap-2.5">
              <span aria-hidden className="w-3 shrink-0 select-none text-center text-destructive">
                ✗
              </span>
              <span className="min-w-0 break-words text-destructive">{record.error}</span>
            </li>
          ) : null}
        </ul>

        <div className="mt-3">
          <TimingBreakdown record={record} />
        </div>
      </div>
    </div>
  )
}

function scopeIdFromWired(entry: WiredEntry): string {
  return entry.scope.type === "store" ? "store" : entry.scope.agent_id
}

function formatFlowClock(ms: number): string {
  return new Date(ms).toLocaleTimeString(undefined, {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  })
}

/** Horizontal recent-call band; each event is requester → mcpstore → upstream. */
function CallFlowDiagram({
  followingLatest,
  labelById,
  onOpenAgents,
  onOpenScope,
  onSelectCall,
  onSelectLatest,
  recent,
  selectedCallId,
  wired,
}: {
  followingLatest: boolean
  labelById: Map<string, string>
  onOpenAgents?: () => void
  onOpenScope?: (scopeId: string) => void
  onSelectCall: (callId: string) => void
  onSelectLatest: () => void
  recent: GatewayRequestRecord[]
  selectedCallId: string | null
  wired: WiredEntry[]
}) {
  const { t } = useI18n()

  return (
    <div className="flex w-full min-w-0 shrink-0 flex-col gap-3">
      <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1.5">
        <span className="shrink-0 text-xs font-medium text-muted-foreground">
          {t("gatewayWiredTitle")}
          {wired.length > 0 ? ` (${wired.length})` : ""}
        </span>
        {wired.length === 0 ? (
          <button
            type="button"
            className={cn(
              "rounded-md border border-dashed border-border/70 px-2 py-0.5 text-xs text-muted-foreground",
              onOpenAgents && "hover:bg-muted/40",
            )}
            onClick={onOpenAgents}
          >
            {t("gatewayFlowEmptyAgent")}
          </button>
        ) : (
          <div className="flex min-w-0 flex-wrap items-center gap-1.5">
            {wired.map((entry) => {
              const label = labelById.get(entry.client_id) ?? entry.client_id
              return (
                <button
                  key={entry.client_id}
                  type="button"
                  className={cn(
                    "inline-flex max-w-full items-center gap-1.5 rounded-md px-1.5 py-0.5 text-xs font-medium",
                    onOpenScope && "hover:bg-muted/50",
                  )}
                  onClick={
                    onOpenScope ? () => onOpenScope(scopeIdFromWired(entry)) : undefined
                  }
                >
                  <CallerLogo clientId={entry.client_id} label={label} />
                  <span className="truncate">{label}</span>
                </button>
              )
            })}
          </div>
        )}
      </div>

      <div className="flex min-w-0 flex-col gap-2">
        <div className="flex items-center justify-between gap-2">
          <h3 className="text-sm font-semibold tracking-tight">{t("gatewayFlowRecentCalls")}</h3>
          {!followingLatest && selectedCallId ? (
            <button
              type="button"
              className="text-xs font-medium text-muted-foreground hover:text-foreground"
              onClick={onSelectLatest}
            >
              {t("gatewayFlowLatestLink")} ↓
            </button>
          ) : (
            <span className="text-xs text-muted-foreground">{t("gatewayFlowLatestLink")} ↓</span>
          )}
        </div>

        {recent.length === 0 ? (
          <div className="flex min-h-[7.5rem] items-center justify-center rounded-lg border border-dashed border-border/70 bg-muted/20 px-3 text-sm text-muted-foreground">
            {t("gatewayFlowWaitingFirst")}
          </div>
        ) : (
          <div className="relative grid min-w-0 grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-5">
            <div
              aria-hidden
              className="pointer-events-none absolute top-[4.25rem] right-3 left-3 hidden h-px bg-border/70 lg:block"
            />
            {recent.map((record) => {
              const selected = record.call_id === selectedCallId
              const active = isGatewayRequestActive(record)
              const callerLabel = record.caller
                ? (labelById.get(record.caller) ?? record.caller)
                : t("gatewayCallDirect")
              const routedName = record.upstream_name || record.name
              return (
                <button
                  key={record.call_id}
                  type="button"
                  aria-pressed={selected}
                  onClick={() => onSelectCall(record.call_id)}
                  className={cn(
                    "relative flex min-h-[11.5rem] min-w-0 flex-col gap-2 rounded-xl border bg-card p-2.5 text-left shadow-xs outline-none transition-colors",
                    "focus-visible:ring-[3px] focus-visible:ring-ring/50",
                    selected
                      ? "border-foreground/40 bg-muted/40 ring-1 ring-foreground/15"
                      : "border-border/70 hover:bg-muted/20",
                    active && "ring-1 ring-orange-400/60",
                  )}
                >
                  <div className="flex items-center justify-between gap-2">
                    <time
                      className="font-mono text-[11px] tabular-nums text-muted-foreground"
                      dateTime={new Date(record.at_unix_ms).toISOString()}
                    >
                      {formatFlowClock(record.at_unix_ms)}
                    </time>
                    <span
                      className={cn(
                        "relative z-10 flex size-5 items-center justify-center rounded-full border bg-card",
                        active
                          ? "border-orange-400 text-orange-500"
                          : record.success
                            ? "border-emerald-500/40 text-emerald-600 dark:text-emerald-400"
                            : "border-destructive/40 text-destructive",
                      )}
                    >
                      {active ? (
                        <CircleIcon className="size-2.5 fill-current" />
                      ) : record.success ? (
                        <CheckIcon className="size-3" />
                      ) : (
                        <XIcon className="size-3" />
                      )}
                    </span>
                  </div>

                  <div className="flex min-w-0 flex-1 flex-col gap-1.5">
                    <FlowStage
                      icon={<CallerLogo clientId={record.caller} label={callerLabel} />}
                      title={callerLabel}
                      detail={record.name}
                      monoDetail
                    />
                    <FlowStageRail />
                    <FlowStage
                      icon={<MarkIcon className="size-5" />}
                      title="mcpstore"
                      detail={
                        record.phase === "routing"
                          ? t("gatewayFlowCalling")
                          : record.upstream_name && record.upstream_name !== record.name
                            ? `${record.name} → ${routedName}`
                            : routedName
                      }
                      monoDetail
                    />
                    <FlowStageRail />
                    <FlowStage
                      icon={<DefaultServiceIcon className="size-5" />}
                      title={record.service_name || t("gatewayFlowEmptyService")}
                      detail={
                        active
                          ? t("gatewayFlowCalling")
                          : `${record.success ? "✓" : "✗"} ${record.duration_ms} ms`
                      }
                      detailClassName={
                        active
                          ? "text-orange-600 dark:text-orange-400"
                          : record.success
                            ? "text-emerald-700 dark:text-emerald-400"
                            : "text-destructive"
                      }
                    />
                  </div>
                </button>
              )
            })}
          </div>
        )}
      </div>
    </div>
  )
}

function FlowStageRail() {
  return <div aria-hidden className="mx-2 h-2 w-px self-start bg-border/80" />
}

function FlowStage({
  detail,
  detailClassName,
  icon,
  monoDetail,
  title,
}: {
  detail: string
  detailClassName?: string
  icon: ReactNode
  monoDetail?: boolean
  title: string
}) {
  return (
    <div className="flex min-w-0 items-start gap-2">
      <span className="mt-0.5 flex size-6 shrink-0 items-center justify-center overflow-hidden rounded-md bg-muted/40 text-muted-foreground">
        {icon}
      </span>
      <div className="min-w-0 flex-1">
        <div className="truncate text-xs font-semibold leading-tight">{title}</div>
        <div
          className={cn(
            "truncate text-[11px] leading-tight text-muted-foreground",
            monoDetail && "font-mono",
            detailClassName,
          )}
          title={detail}
        >
          {detail}
        </div>
      </div>
    </div>
  )
}

function CallerLogo({ clientId, label }: { clientId: string | null; label: string }) {
  const [broken, setBroken] = useState(false)
  const src = clientId && !broken ? appApiUrl(`/plugins/${clientId}/icon`) : null
  if (src) {
    return (
      <img
        src={src}
        alt=""
        className="size-5 object-contain"
        aria-hidden
        loading="lazy"
        onError={() => setBroken(true)}
      />
    )
  }
  if (!clientId) {
    return <TerminalIcon className="size-3.5" aria-hidden />
  }
  return (
    <span
      aria-hidden
      className="flex size-5 items-center justify-center text-[10px] font-semibold uppercase text-muted-foreground"
    >
      {label.slice(0, 1) || "?"}
    </span>
  )
}
