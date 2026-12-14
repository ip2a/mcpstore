import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react"
import {
  AlertCircleIcon,
  ArrowRightToLineIcon,
  CheckIcon,
  CheckLineIcon,
  CircleIcon,
  DnaIcon,
  LampDeskIcon,
  ScrollTextIcon,
  SettingsIcon,
  StickyNotesIcon,
  TerminalIcon,
  TreePineIcon,
  WrenchIcon,
  XIcon,
} from "lucide-react"
import { toast } from "sonner"

import { DefaultServiceIcon } from "@/components/shared/default-service-icon"
import { CallPayloadDetails } from "./call-payload-details"
import { MarkIcon } from "@/components/shared/mark-icon"
import { McpIcon } from "@/components/shared/mcp-icon"
import { useScopeServicesQuery, useScopesQuery } from "@/features/agents/queries"
import { PanelCard } from "@/components/shared/panel-card"
import { WorkspacePageHeader } from "@/components/shared/workspace-page-header"
import {
  WORKSPACE_LIST_INSET_CLASSNAME,
  WORKSPACE_PANEL_CLASSNAME,
  WORKSPACE_TABS_CLASSNAME,
  WORKSPACE_TOOLBAR_CLASSNAME,
} from "@/components/shared/workspace-toolbar"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import {
  CodeBlock,
  CodeBlockActions,
  CodeBlockBody,
  CodeBlockCopyButton,
  CodeBlockHeader,
} from "@/components/ui/code-block"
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
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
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
import { formatMessageParts, type I18nKey } from "@/lib/i18n-core"
import type { ReactNode } from "react"
import { useI18n } from "@/lib/i18n-context"
import {
  startMcpHub,
  stopMcpHub,
  type GatewayBoot,
  type GatewayRequestRecord,
  type McpHubOptions,
} from "@/lib/api"
import {
  DIALOG_DETAIL_ASIDE,
  DIALOG_DETAIL_GRID,
  DIALOG_DETAIL_RAIL,
  DIALOG_SIZE,
} from "@/components/shared/dialog-size"
import { cn } from "@/lib/utils"

const DEFAULT_LAUNCH_OPTIONS: McpHubOptions = {
  transport: "streamable-http",
  scope: "store",
  host: "127.0.0.1",
  path: "/mcp",
}

export function GatewayView({
  onOpenScope,
  onOpenService,
  onOpenPrimitive,
}: {
  onOpenScope?: (scopeId: string) => void
  onOpenService?: (serviceName: string) => void
  onOpenPrimitive?: (record: GatewayRequestRecord) => void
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
  const scopeIdByCaller = new Map(
    (wired.data ?? []).map((entry) => [
      entry.client_id,
      entry.scope.type === "store" ? "store" : entry.scope.agent_id,
    ]),
  )
  const [pausedRecords, setPausedRecords] = useState<GatewayRequestRecord[] | null>(null)
  const followingLatest = pausedRecords === null
  const recent = pausedRecords ?? records
  const selected = pausedRecords?.find((record) => record.call_id === selectedCallId) ?? latest

  const defaultPort = meta.data?.settings?.gateway?.port
  useEffect(() => {
    if (defaultPort) {
      setLaunchOptions((prev) => (prev.port ? prev : { ...prev, port: defaultPort }))
    }
  }, [defaultPort])

  // What the running launch actually serves, from the status payload.
  const servedScopeChips = useMemo(() => {
    if (!status.data?.running) return []
    const chips: string[] = []
    if (status.data.scope === "store" || !status.data.scope) {
      chips.push(t("gatewayScopeStore"))
    } else if (status.data.scope.startsWith("agent:")) {
      chips.push(status.data.scope.slice("agent:".length))
    }
    for (const agent of status.data.agent_scopes ?? []) chips.push(agent)
    return chips
  }, [status.data?.running, status.data?.scope, status.data?.agent_scopes, t])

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
        subtitle={t("gatewayWorkspaceDescription")}
      />

      <LaunchSettingsDialog
        busy={busy !== null || starting}
        running={status.data?.running === true}
        onOpenChange={setSettingsOpen}
        onStart={handleStart}
        open={settingsOpen}
        options={launchOptions}
        setOptions={setLaunchOptions}
      />

      <PanelCard className={WORKSPACE_PANEL_CLASSNAME}>
        <div className={WORKSPACE_TABS_CLASSNAME}>
          <div className={WORKSPACE_TOOLBAR_CLASSNAME}>
            <div className="min-w-0 flex-1">
              {busy === "stop" ? (
                <div
                  role="status"
                  className="flex items-center gap-2 text-sm text-muted-foreground"
                >
                  <Spinner />
                  {t("gatewayStopping")}
                </div>
              ) : starting || failed || busy === "start" ? (
                <GatewayBootProgress
                  boot={busy === "start" && !starting ? null : boot}
                  failed={failed && busy !== "start"}
                />
              ) : (
                <p
                  className="truncate text-sm text-muted-foreground"
                  title={t("gatewayFlowOverviewBlurb")}
                >
                  {t("gatewayFlowOverviewBlurb")}
                </p>
              )}
            </div>
            <div className="ml-auto flex min-w-0 shrink-0 flex-wrap items-center justify-end gap-2">
              <span
                role="status"
                className="flex items-center gap-2 whitespace-nowrap text-sm text-muted-foreground"
              >
                <span
                  aria-hidden="true"
                  className={cn(
                    "size-2 rounded-full",
                    status.data?.running
                      ? "bg-emerald-500"
                      : starting
                        ? "bg-amber-500"
                        : failed
                          ? "bg-destructive"
                          : "bg-muted-foreground",
                  )}
                />
                {status.data?.running
                  ? t("homeRunning")
                  : starting
                    ? t("gatewayStarting")
                    : failed
                      ? t("gatewayBootFailed")
                      : t("gatewayStopped")}
              </span>
              {status.data?.running ? (
                <span className="flex min-w-0 flex-wrap items-center gap-1">
                  {servedScopeChips.map((chip) => (
                    <span
                      key={chip}
                      className="whitespace-nowrap rounded-full border bg-muted/40 px-2 py-0.5 font-mono text-[11px] text-muted-foreground"
                    >
                      {chip}
                    </span>
                  ))}
                </span>
              ) : null}
              <Button
                aria-label={t("gatewaySettings")}
                title={t("gatewaySettings")}
                disabled={busy !== null || starting}
                size="icon-sm"
                variant="ghost"
                onClick={() => setSettingsOpen(true)}
              >
                <SettingsIcon />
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

          <div
            className={cn(
              WORKSPACE_LIST_INSET_CLASSNAME,
              "flex min-h-0 flex-1 flex-col gap-3 overflow-hidden",
            )}
          >
            <CallFlowDiagram
              followingLatest={followingLatest}
              labelById={labelById}
              onSelectCall={(callId) => {
                setPausedRecords(recent)
                setSelectedCallId(callId)
              }}
              onSelectLatest={() => {
                setPausedRecords(null)
                setSelectedCallId(null)
              }}
              recent={recent}
              selectedCallId={selected?.call_id ?? null}
            />

            <div className="shrink-0 border-t border-border/50" />

            <div className="flex min-h-0 flex-1 flex-col gap-2 overflow-hidden py-1">
              <div className="shrink-0 space-y-0.5">
                <h3 className="text-base font-semibold">{t("gatewayFlowLatestTitle")}</h3>
              </div>
              <div className="min-h-0 flex-1 overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
                <LatestCallNarrative
                  callerLabel={selected?.caller ? labelById.get(selected.caller) : undefined}
                  callerScopeId={
                    selected?.caller ? scopeIdByCaller.get(selected.caller) : undefined
                  }
                  onOpenScope={onOpenScope}
                  onOpenService={onOpenService}
                  onOpenPrimitive={onOpenPrimitive}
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
      <div role="alert" className="flex items-center gap-2 text-xs text-destructive">
        <AlertCircleIcon className="size-4 shrink-0" />
        <span className="truncate" title={boot?.error || t("gatewayBootFailedDescription")}>
          {t("gatewayBootFailed")}: {boot?.error || t("gatewayBootFailedDescription")}
        </span>
      </div>
    )
  }
  if (!boot) {
    return (
      <div role="status" aria-live="polite" className="flex items-center gap-2 text-xs">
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
      className="@container/progress flex min-w-0 items-center gap-3 overflow-hidden whitespace-nowrap text-xs"
    >
      {BOOT_STEP_LABEL_KEYS.map((labelKey, index) => (
        <span
          key={labelKey}
          className={cn(
            "items-center gap-2",
            index === currentStep ? "flex" : "hidden @lg/progress:flex",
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
  running,
  onOpenChange,
  onStart,
  open,
  options,
  setOptions,
}: {
  busy: boolean
  running: boolean
  onOpenChange: (open: boolean) => void
  onStart: (options: McpHubOptions, persistPort: boolean) => void
  open: boolean
  options: McpHubOptions
  setOptions: (update: (prev: McpHubOptions) => McpHubOptions) => void
}) {
  const { t } = useI18n()
  const scopesQuery = useScopesQuery()
  const [persistPort, setPersistPort] = useState(true)
  const [activeTab, setActiveTab] = useState("preview")
  const isHttp = options.transport === "streamable-http"

  const previewText = useMemo(() => {
    if (options.transport === "stdio") return JSON.stringify({ transport: "stdio" }, null, 2)
    const host = options.host || "127.0.0.1"
    const port = options.port ?? 1230
    const path = options.path || "/mcp"
    return JSON.stringify(
      { transport: "streamable-http", url: `http://${host}:${port}${path}` },
      null,
      2,
    )
  }, [options.transport, options.host, options.port, options.path])

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        className={cn(
          "@container flex max-h-none max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none",
          DIALOG_SIZE,
        )}
      >
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[560px]:px-5">
          <DialogTitle className="truncate font-mono">{t("gatewaySettings")}</DialogTitle>
          <DialogDescription className="sr-only">
            {t("gatewayWorkspaceDescription")}
          </DialogDescription>
        </DialogHeader>

        <div className={DIALOG_DETAIL_GRID}>
          <div className={DIALOG_DETAIL_RAIL}>
            <div className="m-auto flex w-full min-w-0 flex-col items-center gap-3 text-center">
              <span aria-hidden className="flex size-16 shrink-0 items-center justify-center">
                <MarkIcon className="size-16 text-foreground" />
              </span>
              <div className="min-w-0 w-full">
                <p className="truncate font-mono text-base font-semibold">mcpstore</p>
                <p className="mt-1 text-xs text-muted-foreground">{t("gatewaySettings")}</p>
              </div>
            </div>
          </div>

          <aside className={DIALOG_DETAIL_ASIDE}>
            <Tabs
              value={activeTab}
              onValueChange={setActiveTab}
              className="flex min-h-0 flex-1 flex-col gap-3 @min-[560px]:gap-4"
            >
              <TabsList
                variant="line"
                className="h-9 w-fit max-w-full shrink-0 justify-start overflow-x-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden"
              >
                <TabsTrigger value="preview" className="flex-none">
                  {t("preview")}
                </TabsTrigger>
                <TabsTrigger value="edit" className="flex-none">
                  {t("edit")}
                </TabsTrigger>
              </TabsList>

              <TabsContent value="preview" className="flex min-h-0 flex-1 flex-col overflow-hidden">
                <CodeBlock
                  variant="response"
                  className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-lg border-0 bg-[#1d1e22] p-0.5 text-white shadow-[0_4px_30px_rgba(0,0,0,0.5)]"
                >
                  <CodeBlockHeader
                    variant="response"
                    className="shrink-0 border-0 bg-transparent px-2.5 py-2.5 text-[#d4d4d4]"
                  >
                    <CodeBlockActions>
                      <CodeBlockCopyButton
                        value={previewText}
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
                    <div className="min-h-0 flex-1 overflow-auto px-2.5 pb-2.5 font-mono text-sm leading-relaxed text-[#b6cea8] whitespace-pre-wrap [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
                      {previewText}
                    </div>
                  </CodeBlockBody>
                </CodeBlock>
              </TabsContent>

              <TabsContent value="edit" className="min-h-0 flex-1 overflow-hidden">
                <div className="flex h-full min-h-0 flex-col overflow-x-hidden overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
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
                      <Label>{t("gatewayScopeMultiple")}</Label>
                      <div className="flex flex-wrap gap-1.5">
                        <button
                          type="button"
                          disabled={busy}
                          onClick={() =>
                            setOptions((prev) => ({
                              ...prev,
                              scope: "store",
                            }))
                          }
                          className={cn(
                            "rounded-full border px-3 py-1 text-xs transition-colors disabled:opacity-50",
                            (options.scope ?? "store") === "store"
                              ? "border-primary bg-primary text-primary-foreground"
                              : "bg-background text-muted-foreground hover:bg-accent",
                          )}
                        >
                          {t("gatewayScopeStore")}
                        </button>
                        {(scopesQuery.data ?? [])
                          .filter((entry) => entry.scope.type === "agent")
                          .map((entry) => {
                            if (entry.scope.type !== "agent") return null
                            const agentId = entry.scope.agent_id
                            const selected = (options.agentScopes ?? []).includes(agentId)
                            return (
                              <button
                                key={agentId}
                                type="button"
                                disabled={busy}
                                onClick={() =>
                                  setOptions((prev) => ({
                                    ...prev,
                                    agentScopes: selected
                                      ? (prev.agentScopes ?? []).filter((id) => id !== agentId)
                                      : [...(prev.agentScopes ?? []), agentId],
                                  }))
                                }
                                className={cn(
                                  "rounded-full border px-3 py-1 font-mono text-xs transition-colors disabled:opacity-50",
                                  selected
                                    ? "border-primary bg-primary text-primary-foreground"
                                    : "bg-background text-muted-foreground hover:bg-accent",
                                )}
                              >
                                {agentId}
                              </button>
                            )
                          })}
                      </div>
                      <p className="text-xs text-muted-foreground">
                        {running ? t("gatewayScopeRestartHint") : t("gatewayScopeMultipleHint")}
                      </p>
                    </div>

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
                          setOptions((prev) => ({
                            ...prev,
                            instanceId: event.target.value || undefined,
                          }))
                        }
                        placeholder={t("gatewayInstanceIdPlaceholder")}
                      />
                    </div>

                    <div className="flex flex-col gap-1.5">
                      <Label>{t("gatewaySessionKey")}</Label>
                      <Input
                        value={options.sessionKey ?? ""}
                        onChange={(event) =>
                          setOptions((prev) => ({
                            ...prev,
                            sessionKey: event.target.value || undefined,
                          }))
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
                </div>
              </TabsContent>
            </Tabs>
          </aside>
        </div>

        <div className="shrink-0 border-t px-5 py-3.5">
          <DialogFooter className="sm:justify-between">
            <div className="flex flex-col-reverse gap-2 sm:flex-row">
              <Button disabled={busy} onClick={() => onStart(options, isHttp && persistPort)}>
                {busy ? <Spinner data-icon="inline-start" /> : null}
                {busy ? t("gatewayStarting") : t("gatewayStart")}
              </Button>
            </div>
          </DialogFooter>
        </div>
      </DialogContent>
    </Dialog>
  )
}

/** Session-log line roles (prefix glyph + color only; copy unchanged). */
type NarrativeKind = "muted" | "emphasis" | "ok" | "error" | "detail" | "mapping"

const NARRATIVE_PREFIX: Record<
  NarrativeKind,
  { glyph: string; className: string; icon?: React.ComponentType<{ className?: string }> }
> = {
  muted: { glyph: "", className: "text-muted-foreground", icon: LampDeskIcon },
  detail: { glyph: "│", className: "text-muted-foreground" },
  emphasis: { glyph: "", className: "text-sky-600 dark:text-sky-400", icon: ArrowRightToLineIcon },
  ok: { glyph: "", className: "text-emerald-600 dark:text-emerald-400", icon: CheckLineIcon },
  error: { glyph: "✗", className: "text-destructive" },
  mapping: { glyph: "", className: "text-pink-600 dark:text-pink-400", icon: DnaIcon },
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
    <details open className="group border-t border-border/60 pt-2 open:pb-0">
      <summary className="flex cursor-pointer list-none items-center gap-2 text-[11px] text-muted-foreground marker:content-none [&::-webkit-details-marker]:hidden">
        <span
          aria-hidden
          className="text-muted-foreground/70 transition-transform group-open:rotate-90"
        >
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

const NARRATIVE_PRIMITIVES = {
  tool: {
    labelKey: "gatewayCallKindTool",
    icon: WrenchIcon,
    methodKey: "gatewayFlowNarrativeToolCall" as const,
  },
  prompt: {
    labelKey: "gatewayCallKindPrompt",
    icon: ScrollTextIcon,
    methodKey: "gatewayFlowNarrativePromptGet" as const,
  },
  resource: {
    labelKey: "gatewayCallKindResource",
    icon: StickyNotesIcon,
    methodKey: "gatewayFlowNarrativeResourceRead" as const,
  },
} as const

type NarrativeStep = { key: Extract<I18nKey, `gatewayFlowNarrative${string}`>; kind: NarrativeKind }

function buildNarrativeSteps(
  record: GatewayRequestRecord,
  requestKey: NarrativeStep["key"],
): NarrativeStep[] {
  const steps: NarrativeStep[] = [{ key: requestKey, kind: "muted" }]
  if (record.phase === "routing") {
    steps.push({ key: "gatewayFlowNarrativeRouting", kind: "emphasis" })
  } else if (record.upstream_name !== null) {
    steps.push({ key: "gatewayFlowNarrativeRouted", kind: "emphasis" })
    const mappingKey = record.namespace_applied
      ? record.name_mapped
        ? "gatewayFlowNarrativeNamespaceAndMapping"
        : "gatewayFlowNarrativeNamespace"
      : record.name_mapped
        ? "gatewayFlowNarrativeNameMapped"
        : "gatewayFlowNarrativePassThrough"
    steps.push({
      key: mappingKey,
      kind: record.namespace_applied || record.name_mapped ? "mapping" : "muted",
    })
  } else {
    steps.push(
      record.phase === "failed"
        ? { key: "gatewayFlowNarrativeRouteFailed", kind: "error" }
        : { key: "gatewayFlowNarrativeRouteMissing", kind: "detail" },
    )
  }
  switch (record.phase) {
    case "routing":
      steps.push({ key: "gatewayFlowNarrativeCallWaiting", kind: "muted" })
      break
    case "calling_upstream":
      steps.push({ key: "gatewayFlowNarrativeCalling", kind: "emphasis" })
      break
    case "succeeded":
      steps.push({ key: "gatewayFlowNarrativeSucceeded", kind: "ok" })
      break
    case "failed":
      steps.push(
        record.upstream_name === null
          ? { key: "gatewayFlowNarrativeNotCalled", kind: "muted" }
          : { key: "gatewayFlowNarrativeFailed", kind: "error" },
      )
      break
  }
  return steps
}

/** Narrative entity links; a slot becomes a link exactly when an on* handler is given. */
type NarrativeLink = { label: string; onOpen?: () => void }

function LatestCallNarrative({
  callerLabel,
  callerScopeId,
  onOpenScope,
  onOpenService,
  onOpenPrimitive,
  record,
}: {
  callerLabel?: string
  callerScopeId?: string
  onOpenScope?: (scopeId: string) => void
  onOpenService?: (serviceName: string) => void
  onOpenPrimitive?: (record: GatewayRequestRecord) => void
  record: GatewayRequestRecord | null
}) {
  const { t } = useI18n()
  const services = useScopeServicesQuery({ type: "all" }, { enabled: Boolean(record?.instance_id) })
  if (!record) {
    return (
      <div className="flex h-full min-h-[7rem] items-center justify-center rounded-lg border border-dashed border-border bg-muted/30 px-4" />
    )
  }

  const steps = buildNarrativeSteps(record, NARRATIVE_PRIMITIVES[record.kind].methodKey)
  const service = services.data?.find((item) => item.instance_id === record.instance_id)
  const { labelKey, icon: PrimitiveIcon } = NARRATIVE_PRIMITIVES[record.kind]
  const values = {
    caller: callerLabel ?? record.caller ?? t("gatewayCallDirect"),
    brand: "mcpstore",
    service: record.service_name,
    upstream: record.upstream_name,
    name: record.name,
    kind: t(labelKey),
    ms: record.duration_ms,
    time: formatFlowClock(record.at_unix_ms),
  }
  function renderSlot(slot: string, label: string, offset: number): ReactNode {
    let icon: ReactNode
    const primitive = slot === "kind" || slot === "name" || slot === "upstream"
    if (primitive) {
      if (!label) return label
      icon = slot === "kind" ? null : <PrimitiveIcon aria-hidden className="size-4 shrink-0" />
    } else if (slot === "brand") icon = <MarkIcon />
    else if (slot === "caller" && record?.caller)
      icon = <CallerLogo key={record.caller} clientId={record.caller} label={label} />
    else if (slot === "service" && label)
      icon = (
        <McpIcon
          key={service?.instance_id}
          icons={service?.mcp?.serverInfo?.icons}
          fallback={<DefaultServiceIcon className="size-4" />}
          className="size-4"
        />
      )
    else return label
    function narrativeLink(): NarrativeLink | null {
      switch (slot) {
        case "caller":
          return onOpenScope && callerScopeId
            ? {
                label: t("gatewayFlowOpenCallerScope", { caller: label }),
                onOpen: () => onOpenScope(callerScopeId),
              }
            : null
        case "service":
          return onOpenService && record?.service_name
            ? {
                label: t("gatewayFlowOpenService", { service: record.service_name }),
                onOpen: () => onOpenService(record.service_name),
              }
            : null
        case "name":
        case "upstream":
          return onOpenPrimitive && record?.instance_id
            ? {
                label: t("gatewayFlowOpenPrimitive", { name: label }),
                onOpen: () => onOpenPrimitive(record),
              }
            : null
        default:
          return null
      }
    }
    const className = cn(
      // Icons are 16px boxes next to 12px/19.5px text: `align-middle` centers them
      // on baseline + x-height/2, which lands ~0.7px low next to CJK glyphs, so
      // nudge up to the visual center.
      "font-semibold [&>*]:mr-1 [&>*]:inline-block [&>*]:size-[16px] [&>*]:shrink-0 [&>*]:relative [&>*]:align-middle [&>*]:-top-[0.75px]",
      primitive
        ? "text-pink-700 dark:text-pink-400"
        : slot === "brand"
          ? "text-amber-700 dark:text-amber-400"
          : "text-blue-700 dark:text-blue-400",
    )
    const link = narrativeLink()
    if (link?.onOpen) {
      return (
        <button
          key={`${slot}-${offset}`}
          type="button"
          className={cn(className, "cursor-pointer rounded-sm hover:underline")}
          title={link.label}
          onClick={link.onOpen}
        >
          {icon}
          {label}
        </button>
      )
    }
    return (
      <span key={`${slot}-${offset}`} className={className}>
        {icon}
        {label}
      </span>
    )
  }

  return (
    <div className="flex h-full min-h-0 flex-col overflow-hidden rounded-lg border border-border bg-muted/30 text-foreground">
      <div className="min-h-0 flex-1 overflow-y-auto px-3 py-2.5 font-mono text-[12px] leading-relaxed [scrollbar-width:none] [&::-webkit-scrollbar]:hidden">
        <ul className="flex flex-col gap-1">
          {steps.map((step) => {
            const prefix = NARRATIVE_PREFIX[step.kind]
            const PrefixIcon = prefix.icon
            return (
              <li key={step.key} className="flex items-start gap-2.5">
                <span
                  aria-hidden
                  className={cn(
                    "flex h-5 w-4 shrink-0 select-none items-center justify-center text-center",
                    prefix.className,
                  )}
                >
                  {PrefixIcon ? <PrefixIcon className="size-3.5 shrink-0" /> : prefix.glyph}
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
                  {formatMessageParts(t(step.key), values, renderSlot)}
                </span>
              </li>
            )
          })}
          {record.error ? (
            <li className="flex items-start gap-2.5">
              <span
                aria-hidden
                className="flex h-5 w-4 shrink-0 select-none items-center justify-center text-center text-destructive"
              >
                ✗
              </span>
              <span className="min-w-0 break-words text-destructive">{record.error}</span>
            </li>
          ) : null}
        </ul>

        <div className="mt-3">
          <TimingBreakdown record={record} />
          <CallPayloadDetails
            key={record.call_id}
            callId={record.call_id}
            active={isGatewayRequestActive(record)}
            targetName={record.name || record.upstream_name || t("unknown")}
            targetKind={t(labelKey)}
            targetIcon={<PrimitiveIcon aria-hidden className="size-16" />}
            serviceName={record.service_name}
          />
        </div>
      </div>
    </div>
  )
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
  onSelectCall,
  onSelectLatest,
  recent: records,
  selectedCallId,
}: {
  followingLatest: boolean
  labelById: Map<string, string>
  onSelectCall: (callId: string) => void
  onSelectLatest: () => void
  recent: GatewayRequestRecord[]
  selectedCallId: string | null
}) {
  const { t } = useI18n()

  const band = useRef<HTMLDivElement>(null)
  const [width, setWidth] = useState(0)
  const [hasEarlier, setHasEarlier] = useState(false)
  const hasRecords = records.length > 0
  useLayoutEffect(() => {
    const el = band.current
    if (!hasRecords || !el) return
    const measure = () => setWidth(el.clientWidth)
    measure()
    const observer = new ResizeObserver(measure)
    observer.observe(el)
    return () => observer.disconnect()
  }, [hasRecords])
  const cardWidth = 188
  const columns = Math.max(1, Math.floor(width / cardWidth))
  const recent = records.slice(-2 * columns)
  useLayoutEffect(() => {
    const el = band.current
    if (!el) return
    if (followingLatest) el.scrollLeft = el.scrollWidth
    setHasEarlier(el.scrollLeft > 1)
  }, [followingLatest, records, width])

  return (
    <div className="flex w-full min-w-0 shrink-0 flex-col gap-3">
      <div className="flex min-w-0 flex-col gap-2">
        <div className="flex items-center justify-between gap-2">
          <h3 className="text-sm font-semibold tracking-tight">{t("gatewayFlowRecentCalls")}</h3>
          {!followingLatest && selectedCallId ? (
            <button
              type="button"
              className="text-xs font-medium text-muted-foreground hover:text-foreground"
              onClick={onSelectLatest}
            >
              {t("gatewayFlowResume")} →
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
          <div
            ref={band}
            onScroll={({ currentTarget: el }) => {
              setHasEarlier(el.scrollLeft > 1)
              if (
                followingLatest &&
                selectedCallId &&
                el.scrollWidth - el.clientWidth - el.scrollLeft > 1
              )
                onSelectCall(selectedCallId)
            }}
            className={cn(
              "flex min-w-0 overflow-x-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden",
              hasEarlier && "[mask-image:linear-gradient(to_right,transparent,black_14px)]",
            )}
          >
            <div className="flex min-w-full">
              {recent.map((record, index) => {
                const selected = record.call_id === selectedCallId
                const active = isGatewayRequestActive(record)
                const serviceTitle = record.service_name || t("gatewayFlowEmptyService")
                const lastVisible = index === recent.length - 1
                const callerLabel = record.caller
                  ? (labelById.get(record.caller) ?? record.caller)
                  : null
                return (
                  <button
                    key={record.call_id}
                    type="button"
                    aria-pressed={selected}
                    onClick={() => {
                      if (record.call_id !== selectedCallId) onSelectCall(record.call_id)
                    }}
                    style={{ width: cardWidth }}
                    className={cn(
                      "relative flex shrink-0 flex-col items-stretch border-b-2 border-r border-border/60 px-2.5 pt-2.5 pb-2.5 text-left outline-none transition-colors",
                      index === 0 && "border-l",
                      selected
                        ? "border-b-foreground/50 bg-muted/50"
                        : "border-b-transparent hover:bg-muted/25",
                      "focus-visible:ring-[3px] focus-visible:ring-ring/50",
                    )}
                  >
                    <div className="flex items-center justify-between gap-1.5">
                      <time
                        className={cn(
                          "truncate font-mono text-[11px] tabular-nums",
                          selected ? "text-foreground" : "text-muted-foreground",
                        )}
                        dateTime={new Date(record.at_unix_ms).toISOString()}
                      >
                        {formatFlowClock(record.at_unix_ms)}
                      </time>
                      {callerLabel ? (
                        <CallerLogo clientId={record.caller} label={callerLabel} />
                      ) : null}
                    </div>

                    <div aria-hidden className="relative -mx-2.5 my-2 flex h-4 items-center pl-2.5">
                      <div
                        className={cn(
                          "absolute top-1/2 h-px bg-border",
                          index === 0 ? "left-2.5" : "left-0",
                          lastVisible ? "right-auto w-2.5" : "right-0",
                        )}
                      />
                      <span
                        className={cn(
                          "relative z-10 flex size-4 shrink-0 items-center justify-center rounded-full border bg-card",
                          active
                            ? "border-orange-400 text-orange-500"
                            : record.success
                              ? "border-emerald-600/50 text-emerald-600 dark:text-emerald-400"
                              : "border-destructive/50 text-destructive",
                        )}
                      >
                        {active ? (
                          <CircleIcon className="size-2 fill-current" />
                        ) : record.success ? (
                          <CheckIcon className="size-2.5" />
                        ) : (
                          <XIcon className="size-2.5" />
                        )}
                      </span>
                    </div>

                    <span
                      className="truncate font-mono text-[13px] font-semibold tracking-tight"
                      title={record.name}
                    >
                      {record.name}
                    </span>
                    <span className="mt-1 flex min-w-0 items-center gap-1.5 text-xs text-muted-foreground">
                      <DefaultServiceIcon className="size-3.5 shrink-0" />
                      <span className="truncate" title={serviceTitle}>
                        {serviceTitle}
                      </span>
                    </span>

                    <span className="mt-auto flex items-baseline justify-between gap-x-1.5 pt-2.5 text-[11px]">
                      <span
                        className={cn(
                          "truncate",
                          active
                            ? "text-orange-600 dark:text-orange-400"
                            : record.success
                              ? "text-muted-foreground"
                              : "text-destructive",
                        )}
                      >
                        {active
                          ? t("gatewayFlowCalling")
                          : record.success
                            ? t("gatewayFlowSucceeded")
                            : t("gatewayFlowFailed")}
                      </span>
                      <span className="shrink-0 font-mono tabular-nums text-muted-foreground">
                        {active ? "—" : `${record.duration_ms} ms`}
                      </span>
                    </span>
                  </button>
                )
              })}
            </div>
          </div>
        )}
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
