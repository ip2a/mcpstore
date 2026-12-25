import { useEffect, useMemo, useRef, useState, type FormEvent, type ReactNode } from "react"
import { useQueryClient } from "@tanstack/react-query"
import {
  AlertCircleIcon,
  ArrowDownIcon,
  ArrowUpIcon,
  CircleCheckBigIcon,
  EyeIcon,
  Loader2Icon,
  LockKeyholeIcon,
  RotateCwIcon,
  UnlinkIcon,
} from "lucide-react"
import { AnimatedTrashIcon } from "@/components/ui/animated-trash-icon"

import { DefaultServiceIcon } from "@/components/shared/default-service-icon"
import {
  DIALOG_DETAIL_ASIDE,
  DIALOG_DETAIL_GRID,
  DIALOG_DETAIL_RAIL,
  DIALOG_SIZE,
} from "@/components/shared/dialog-size"
import { McpIcon } from "@/components/shared/mcp-icon"
import { PageSkeleton } from "@/components/shared/page-states"
import { SERVICE_STATUS_LABEL_KEYS } from "@/components/shared/service-status-badge"
import { Badge } from "@/components/ui/badge"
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
import { Spinner } from "@/components/ui/spinner"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import {
  ServiceConfigDescriptionPane,
  ServiceConfigHandshakePane,
  ServiceConfigPreviewPane,
} from "@/features/services/add-service-playground-aside"
import { useServiceAuthQuery, useServiceDetailQuery } from "@/features/services/queries"
import { useServiceRouteQuery } from "@/features/routes/queries"
import {
  ServiceRoutePane,
  type ServiceRoutePaneHandle,
} from "@/features/services/service-route-pane"
import { isAuthFailure } from "@/features/services/auth-failure-hint"
import type { HistoryPanelFilter } from "@/features/history/history-view"
import { LoginActionsTarget, ServiceAuthPanel } from "@/features/services/service-auth-panel"
import { ServiceConfigFormFields } from "@/features/services/service-config-form-fields"
import {
  isServiceRunning,
  isServiceStarting,
  ServiceConnectionButton,
} from "@/features/services/service-connection-button"
import {
  deriveServiceDisplayStatus,
  explainServiceStatus,
  type ServiceStatusKind,
} from "@/features/services/service-display-status"
import {
  ServiceRestartPolicySelect,
  ServiceStartupPolicySelect,
} from "@/features/services/service-lifecycle-fields"
import { ServiceUsagePane } from "@/features/services/service-usage-pane"
import { useEditServiceForm } from "@/features/services/use-edit-service-form"
import { useServiceCardSessionFrames } from "@/features/services/use-service-card-session-frames"
import { FrameDetailPane } from "@/features/traces/frame-session-panes"
import { useI18n } from "@/lib/i18n-context"
import { queryKeys } from "@/lib/query-keys"
import type { FrameRecord, ServiceInstance } from "@/lib/api"
import { cn } from "@/lib/utils"

export type ServiceCardAsideTab = "edit" | "preview" | "profile" | "gateway" | "sessions" | "usage"

type DetailAsideTab = ServiceCardAsideTab

const EDIT_TABS = new Set<DetailAsideTab>(["edit", "profile"])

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

/** Map jsonrpc id → request method so bare responses can show whose reply they are. */
function methodByJsonrpcId(frames: FrameRecord[]): Map<string, string> {
  const map = new Map<string, string>()
  for (const frame of frames) {
    if (frame.kind !== "request" || !frame.jsonrpc_id || !frame.method) continue
    map.set(frame.jsonrpc_id, frame.method)
  }
  return map
}

function frameChipTitle(frame: FrameRecord, methods: Map<string, string>): string {
  if (frame.method) return frame.method
  // Responses/errors have no method on the wire — resolve via matching request id.
  if (frame.jsonrpc_id) {
    const paired = methods.get(frame.jsonrpc_id)
    if (paired) return paired
    return `#${frame.jsonrpc_id}`
  }
  return "—"
}

const STATUS_KIND_ICON = {
  ready: CircleCheckBigIcon,
  syncing: Loader2Icon,
  connecting: Loader2Icon,
  retrying: Loader2Icon,
  auth_required: LockKeyholeIcon,
  error: AlertCircleIcon,
  disconnected: UnlinkIcon,
} as const

const STATUS_KIND_COLOR: Record<ServiceStatusKind, string> = {
  ready: "text-emerald-500",
  syncing: "text-amber-500",
  connecting: "text-amber-500",
  retrying: "text-amber-500",
  auth_required: "text-amber-500",
  error: "text-destructive",
  disconnected: "text-muted-foreground",
}

/** Compact frame chip for the card's fixed left rail (~golden-ratio panel). */
function CardSessionFrameChip({
  frame,
  methods,
  selected,
  onSelect,
}: {
  frame: FrameRecord
  methods: Map<string, string>
  selected: boolean
  onSelect: () => void
}) {
  const Arrow = frame.direction === "up" ? ArrowUpIcon : ArrowDownIcon
  const time = new Date(frame.ts_unix_ms).toLocaleTimeString(undefined, {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  })
  const title = frameChipTitle(frame, methods)

  return (
    <button
      type="button"
      onClick={onSelect}
      className={cn(
        "flex w-full min-w-0 flex-col gap-0.5 rounded-md border px-2.5 py-2 text-left transition-colors",
        selected
          ? "border-border bg-secondary"
          : "border-transparent hover:border-border/60 hover:bg-muted/40",
      )}
    >
      <span className="flex min-w-0 items-center gap-1.5">
        <Arrow
          className={cn(
            "size-3 shrink-0",
            frame.direction === "up" ? "text-blue-500" : "text-emerald-500",
          )}
        />
        <span className="min-w-0 flex-1 truncate font-mono text-xs font-medium">{title}</span>
      </span>
      <span className="flex min-w-0 items-center justify-between gap-2 pl-[1.125rem] text-[10px] text-muted-foreground">
        <span className="tabular-nums">{time}</span>
        <span className="truncate">{frame.kind}</span>
      </span>
    </button>
  )
}

function CardSessionStatusChip({
  kind,
  title,
  summary,
  selected,
  onSelect,
}: {
  kind: ServiceStatusKind
  title: string
  summary: string
  selected: boolean
  onSelect: () => void
}) {
  const Icon = STATUS_KIND_ICON[kind]
  const spin = kind === "connecting" || kind === "syncing" || kind === "retrying"
  return (
    <button
      type="button"
      aria-pressed={selected}
      onClick={onSelect}
      className={cn(
        "flex w-full min-w-0 shrink-0 flex-col gap-0.5 rounded-md border px-2.5 py-2 text-left transition-colors",
        selected
          ? "border-border bg-secondary"
          : "border-border/60 hover:bg-muted/40",
      )}
    >
      <span className="flex min-w-0 items-center gap-1.5">
        <Icon
          aria-hidden
          className={cn("size-3 shrink-0", STATUS_KIND_COLOR[kind], spin && "animate-spin")}
        />
        <span className="min-w-0 flex-1 truncate font-mono text-xs font-medium">{title}</span>
      </span>
      <span className="truncate pl-[1.125rem] text-[10px] text-muted-foreground" title={summary}>
        {summary}
      </span>
    </button>
  )
}

function statusDetailTime(unix: number | null | undefined) {
  if (unix == null || unix <= 0) return null
  const date = new Date(unix > 100_000_000_000 ? unix : unix * 1000)
  if (Number.isNaN(date.getTime())) return null
  return date.toLocaleString()
}

function CardSessionStatusDetail({
  kind,
  title,
  summary,
  detail,
  usable,
  nextStep,
  rows,
  at,
}: {
  kind: ServiceStatusKind
  title: string
  summary: string
  detail: string | null
  usable: boolean
  nextStep: string | null
  rows: Array<{ label: string; value: string }>
  at?: number | null
}) {
  const { t } = useI18n()
  const Icon = STATUS_KIND_ICON[kind]
  const spin = kind === "connecting" || kind === "syncing" || kind === "retrying"
  const fullTime = statusDetailTime(at)
  const badgeLabel =
    kind === "ready"
      ? t("statusTitleReady")
      : kind === "syncing"
        ? t("statusTitleSyncing")
        : kind === "connecting"
          ? t("statusTitleConnecting")
          : kind === "retrying"
            ? t("statusTitleRetrying")
            : kind === "auth_required"
              ? t("statusTitleSignInRequired")
              : kind === "error"
                ? t("statusTitleError")
                : t("statusTitleDisconnected")
  return (
    <QuietScroll className="min-h-0 flex-1">
      <div className="flex flex-col gap-3 px-0 py-0">
        <div className="flex flex-col gap-2 border-b pb-3">
          <div className="flex flex-wrap items-center gap-2">
            <Icon
              aria-hidden
              className={cn("size-4 shrink-0", STATUS_KIND_COLOR[kind], spin && "animate-spin")}
            />
            <h2 className="min-w-0 truncate font-mono text-base font-semibold">{title}</h2>
            <Badge variant={kind === "error" ? "destructive" : usable ? "default" : "secondary"}>
              {badgeLabel}
            </Badge>
            {fullTime ? (
              <p
                className="ml-auto shrink-0 text-xs tabular-nums text-muted-foreground"
                title={fullTime}
              >
                {fullTime}
              </p>
            ) : null}
          </div>
          <p className="truncate font-mono text-xs text-muted-foreground" title={summary}>
            {summary}
          </p>
        </div>
        {detail ? (
          <div className="border-b pb-3">
            <p className="whitespace-pre-wrap break-words font-mono text-xs leading-5 text-foreground">
              {detail}
            </p>
          </div>
        ) : null}
        <p
          className={cn(
            "text-xs font-medium",
            usable ? "text-emerald-600 dark:text-emerald-500" : "text-muted-foreground",
          )}
        >
          {usable ? t("statusUsableYes") : t("statusUsableNo")}
        </p>
        <div className="flex flex-col gap-2">
          {rows.map((row) => (
            <div key={row.label} className="flex min-w-0 items-start justify-between gap-3 text-xs">
              <span className="shrink-0 text-muted-foreground">{row.label}</span>
              <span className="min-w-0 break-words text-right font-mono">{row.value}</span>
            </div>
          ))}
        </div>
        {nextStep ? (
          <p className="rounded-md border border-border/60 bg-muted/40 px-3 py-2 text-xs text-muted-foreground">
            {nextStep}
          </p>
        ) : null}
      </div>
    </QuietScroll>
  )
}

export function ServiceCardDialog({
  busy,
  initialTab = "preview",
  onConnect,
  onDelete,
  onDisconnect,
  onOpen,
  onOpenChange,
  onOpenHistory,
  onRestart,
  onUpdated,
  open,
  service: listService,
}: {
  busy: string | null
  initialTab?: DetailAsideTab
  onConnect: (service: ServiceInstance) => void
  onDelete: (service: ServiceInstance) => void
  onDisconnect: (service: ServiceInstance) => void
  onOpen: (service: ServiceInstance) => void
  onOpenChange: (open: boolean) => void
  /** Jump to Traces → history pre-filtered (deep link from the usage pane). */
  onOpenHistory?: (filter: HistoryPanelFilter) => void
  onRestart: (service: ServiceInstance) => void
  onUpdated: () => Promise<void>
  open: boolean
  service: ServiceInstance | null
}) {
  if (!listService) return null

  return (
    <ServiceCardDialogBody
      key={`${listService.instance_id}:${initialTab}`}
      busy={busy}
      initialTab={initialTab}
      listService={listService}
      open={open}
      onConnect={onConnect}
      onDelete={onDelete}
      onDisconnect={onDisconnect}
      onOpen={onOpen}
      onOpenChange={onOpenChange}
      onOpenHistory={onOpenHistory}
      onRestart={onRestart}
      onUpdated={onUpdated}
    />
  )
}

function ServiceCardDialogBody({
  busy,
  initialTab,
  listService,
  onConnect,
  onDelete,
  onDisconnect,
  onOpen,
  onOpenChange,
  onOpenHistory,
  onRestart,
  onUpdated,
  open,
}: {
  busy: string | null
  initialTab: DetailAsideTab
  listService: ServiceInstance
  onConnect: (service: ServiceInstance) => void
  onDelete: (service: ServiceInstance) => void
  onDisconnect: (service: ServiceInstance) => void
  onOpen: (service: ServiceInstance) => void
  onOpenChange: (open: boolean) => void
  onOpenHistory?: (filter: HistoryPanelFilter) => void
  onRestart: (service: ServiceInstance) => void
  onUpdated: () => Promise<void>
  open: boolean
}) {
  const { t } = useI18n()
  const queryClient = useQueryClient()
  const [activeTab, setActiveTab] = useState<DetailAsideTab>(initialTab)
  const [confirmingDelete, setConfirmingDelete] = useState(false)
  const [authSelected, setAuthSelected] = useState(false)
  /** Sessions rail: status chip selected (vs a frame / auth). Default on so Connect lands here. */
  const [statusSelected, setStatusSelected] = useState(true)
  const [loginTarget, setLoginTarget] = useState<HTMLDivElement | null>(null)
  const [gatewayBusy, setGatewayBusy] = useState(false)
  /** After Connect, ignore older sessions so the left rail tracks this attempt. */
  const [connectWatchFromMs, setConnectWatchFromMs] = useState(0)
  const routePaneRef = useRef<ServiceRoutePaneHandle>(null)
  const detailQuery = useServiceDetailQuery(listService, open)
  const service = detailQuery.data || listService
  const authChallenge = useServiceAuthQuery(service).data?.tool_result_challenge != null
  const isSessionsTab = activeTab === "sessions"
  const connecting = isServiceStarting(service.state, busy, service.instance_id)
  // Live stream via watermark; do not followLatest — that would steal selection from the status chip.
  const sessionFrames = useServiceCardSessionFrames(service.instance_id, open && isSessionsTab, {
    followLatest: false,
    notBeforeMs: connectWatchFromMs,
  })
  const sessionMethods = useMemo(
    () => methodByJsonrpcId(sessionFrames.frames),
    [sessionFrames.frames],
  )
  const statusView = useMemo(
    () =>
      explainServiceStatus(service.state, service.effective_config, {
        intentConnecting: connecting,
      }),
    [connecting, service.effective_config, service.state],
  )
  const {
    configFields,
    keyring,
    onSubmit,
    previewFormat,
    policyProps,
    discardPolicies,
    setConfigFields,
    setPreviewFormat,
    submitting,
  } = useEditServiceForm({
    onCancel: () => setActiveTab("preview"),
    onUpdated,
    service,
  })

  useEffect(() => {
    setActiveTab(initialTab)
  }, [initialTab])

  // Once the post-connect session has frames, drop the watermark so later views
  // can still open the latest session normally.
  useEffect(() => {
    if (!connectWatchFromMs || connecting) return
    if (sessionFrames.sessionId) setConnectWatchFromMs(0)
  }, [connectWatchFromMs, connecting, sessionFrames.sessionId])

  const connected = isServiceRunning(service.state)
  const status = deriveServiceDisplayStatus(service.state, service.effective_config)
  // Dialog chrome uses list projection first; route query stays for the editor pane.
  const routeQuery = useServiceRouteQuery(service.service_name, service.scope)
  const serviceRoute = routeQuery.data?.override
  const projectedName =
    serviceRoute?.display_name?.trim() || service.display_name?.trim() || service.service_name
  const scopeLabel =
    service.scope.type === "store" ? t("store") : `${t("agent")} ${service.scope.agent_id}`
  const isEditTab = EDIT_TABS.has(activeTab)
  const isGatewayTab = activeTab === "gateway"
  const showSaveFooter = isEditTab || isGatewayTab
  const editScope = service.scope.type === "store" ? "store" : "agent"
  const editAgentId = service.scope.type === "agent" ? service.scope.agent_id : ""

  const authPanel = (status === "auth_required" || isAuthFailure(service) || authChallenge) && (
    <LoginActionsTarget.Provider value={loginTarget}>
      <ServiceAuthPanel service={service} sessionCard={isSessionsTab} />
    </LoginActionsTarget.Provider>
  )

  function closeThen(action: () => void) {
    onOpenChange(false)
    action()
  }

  function cancelEditing() {
    discardPolicies()
    if (isGatewayTab) routePaneRef.current?.discard()
    setActiveTab("preview")
  }

  async function onFormSubmit(event: FormEvent<HTMLFormElement>) {
    if (isGatewayTab) {
      event.preventDefault()
      await routePaneRef.current?.save()
      return
    }
    if (isEditTab) {
      await onSubmit(event)
      return
    }
    event.preventDefault()
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className={DIALOG_SIZE}>
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[560px]:px-5">
          <DialogTitle className="truncate font-mono">{projectedName}</DialogTitle>
          <DialogDescription className="sr-only">
            {t("serviceListMoreActionsDescription", { name: service.service_name })}
          </DialogDescription>
        </DialogHeader>

        {/* A sign-in need the user can act on here: a 401 on the connection
            (recorded as a failure) or a challenge on a tool result (the
            session stays open, so only the auth view carries it). */}
        {(!authSelected || !isSessionsTab) && <div hidden>{authPanel}</div>}

        <form
          className="flex min-h-0 flex-1 flex-col"
          onSubmit={(event) => void onFormSubmit(event)}
        >
          <div className={DIALOG_DETAIL_GRID}>
            <QuietScroll
              className={cn(
                DIALOG_DETAIL_RAIL,
                isSessionsTab && authPanel && "flex max-h-48 @min-[560px]:max-h-none",
              )}
            >
              {isSessionsTab ? (
                <div className="flex h-full min-h-0 w-full flex-col gap-1">
                  <CardSessionStatusChip
                    kind={statusView.kind}
                    title={t(statusView.titleKey)}
                    summary={t(statusView.summaryKey, statusView.summaryParams)}
                    selected={statusSelected && !(authSelected && authPanel)}
                    onSelect={() => {
                      setAuthSelected(false)
                      setStatusSelected(true)
                    }}
                  />
                  <div className="mx-1 shrink-0 border-t border-border/60" role="separator" />
                  <div className="flex min-h-0 flex-1 flex-col gap-1 overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
                    {sessionFrames.loading ? (
                      <PageSkeleton />
                    ) : sessionFrames.noSession ? (
                      <p className="m-auto px-2 text-center text-xs text-muted-foreground">
                        {connecting || (connectWatchFromMs && !service.state?.failure)
                          ? t("connecting")
                          : t("gatewayFramesEmptyUpstream")}
                      </p>
                    ) : sessionFrames.frames.length === 0 ? (
                      <p className="m-auto px-2 text-center text-xs text-muted-foreground">
                        {connecting ? t("connecting") : t("gatewayFramesNoFrames")}
                      </p>
                    ) : (
                      sessionFrames.frames.map((frame) => (
                        <CardSessionFrameChip
                          key={frame.id}
                          frame={frame}
                          methods={sessionMethods}
                          selected={
                            !statusSelected &&
                            !(authSelected && authPanel) &&
                            frame.id === sessionFrames.selectedId
                          }
                          onSelect={() => {
                            setAuthSelected(false)
                            setStatusSelected(false)
                            sessionFrames.setSelectedId(frame.id)
                          }}
                        />
                      ))
                    )}
                  </div>
                  {authPanel && (
                    <button
                      type="button"
                      lang="en"
                      aria-pressed={authSelected}
                      onClick={() => {
                        setStatusSelected(false)
                        setAuthSelected(true)
                      }}
                      className={cn(
                        "flex w-full min-w-0 shrink-0 flex-col gap-0.5 rounded-md border px-2.5 py-2 text-left",
                        authSelected
                          ? "border-border bg-secondary"
                          : "border-border/60 hover:bg-muted/40",
                      )}
                    >
                      <span className="flex min-w-0 items-center gap-1.5">
                        <LockKeyholeIcon aria-hidden className="size-3 shrink-0 text-amber-500" />
                        <span className="truncate font-mono text-xs font-medium">
                          {status === "auth_required" ? "Sign-in required" : "Authentication"}
                        </span>
                      </span>
                      <span className="truncate pl-[1.125rem] text-[10px] text-muted-foreground">
                        {status === "auth_required" ? "Browser login" : "View auth details"}
                      </span>
                    </button>
                  )}
                </div>
              ) : (
                <button
                  type="button"
                  className="m-auto flex w-full min-w-0 cursor-pointer flex-col items-center gap-3 rounded-lg text-center outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50"
                  aria-label={t("detail")}
                  onClick={() => closeThen(() => onOpen(service))}
                >
                  <span
                    aria-hidden
                    className="flex size-16 shrink-0 items-center justify-center text-muted-foreground"
                  >
                    <McpIcon
                      icons={serviceRoute?.icons ?? service.mcp?.serverInfo?.icons}
                      fallback={<DefaultServiceIcon className="size-16" />}
                      className="size-16"
                    />
                  </span>
                  <div className="min-w-0 w-full">
                    <p className="truncate font-mono text-base font-semibold">{projectedName}</p>
                    {serviceRoute?.description ? (
                      <p className="mt-1 text-xs text-muted-foreground">
                        {serviceRoute.description}
                      </p>
                    ) : null}
                    <p
                      className={cn(
                        "mt-1 text-xs",
                        connected
                          ? "text-emerald-600 dark:text-emerald-500"
                          : "text-muted-foreground",
                      )}
                    >
                      {t(SERVICE_STATUS_LABEL_KEYS[status])}
                    </p>
                  </div>
                </button>
              )}
            </QuietScroll>

            <aside className={DIALOG_DETAIL_ASIDE}>
              <Tabs
                value={activeTab}
                onValueChange={(value) => setActiveTab(value as DetailAsideTab)}
                className="flex min-h-0 flex-1 flex-col gap-3 @min-[560px]:gap-4"
              >
                <TabsList
                  variant="line"
                  className="h-9 w-fit max-w-full shrink-0 justify-start overflow-x-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden"
                >
                  <TabsTrigger value="preview" className="flex-none">
                    {t("preview")}
                  </TabsTrigger>
                  <TabsTrigger value="sessions" className="flex-none">
                    {t("sessions")}
                  </TabsTrigger>
                  <TabsTrigger value="edit" className="flex-none">
                    {t("edit")}
                  </TabsTrigger>
                  <TabsTrigger value="profile" className="flex-none">
                    {t("profile")}
                  </TabsTrigger>
                  <TabsTrigger value="gateway" className="flex-none">
                    {t("gateway")}
                  </TabsTrigger>
                  <TabsTrigger value="usage" className="flex-none">
                    {t("serviceUsageTab")}
                  </TabsTrigger>
                </TabsList>

                <TabsContent
                  value="preview"
                  className="flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  <ServiceConfigPreviewPane
                    agentId={editAgentId}
                    className="h-full [&_textarea]:[scrollbar-width:none] [&_textarea]:[-ms-overflow-style:none] [&_textarea::-webkit-scrollbar]:hidden"
                    fields={configFields}
                    name={service.service_name}
                    previewFormat={previewFormat}
                    scope={editScope}
                    showCli={false}
                    onFieldsChange={setConfigFields}
                    onPreviewFormatChange={setPreviewFormat}
                  />
                </TabsContent>

                <TabsContent value="edit" className="min-h-0 flex-1 overflow-hidden">
                  <QuietScroll className="h-full">
                    <ServiceConfigFormFields
                      fields={configFields}
                      keyring={keyring}
                      onFieldsChange={setConfigFields}
                    />
                  </QuietScroll>
                </TabsContent>

                <TabsContent value="profile" className="min-h-0 flex-1 overflow-hidden">
                  <QuietScroll className="h-full">
                    <div className="flex flex-col gap-5">
                      <Field
                        orientation="horizontal"
                        className="justify-between [&>[data-slot=field-label]]:flex-none"
                      >
                        <FieldLabel htmlFor="card-service-scope">{t("scope")}</FieldLabel>
                        <Input
                          id="card-service-scope"
                          className="w-52 max-w-[13rem]"
                          value={scopeLabel}
                          readOnly
                        />
                      </Field>
                      {policyProps.showLifecycleTab && (
                        <>
                          <ServiceStartupPolicySelect
                            value={policyProps.startupPolicy}
                            onChange={policyProps.onStartupPolicyChange}
                          />
                          <ServiceRestartPolicySelect
                            value={policyProps.restartPolicy}
                            onChange={policyProps.onRestartPolicyChange}
                          />
                        </>
                      )}
                      <ServiceConfigHandshakePane
                        fields={configFields}
                        onFieldsChange={setConfigFields}
                      />
                      <ServiceConfigDescriptionPane
                        fields={configFields}
                        onFieldsChange={setConfigFields}
                      />
                    </div>
                  </QuietScroll>
                </TabsContent>

                <TabsContent value="gateway" className="min-h-0 flex-1 overflow-hidden">
                  <QuietScroll className="h-full">
                    <ServiceRoutePane
                      ref={routePaneRef}
                      hideActions
                      serviceName={service.service_name}
                      scope={service.scope}
                      onBusyChange={setGatewayBusy}
                    />
                  </QuietScroll>
                </TabsContent>

                <TabsContent
                  value="sessions"
                  className="flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  {authSelected && authPanel ? (
                    <QuietScroll className="min-h-0 p-3">{authPanel}</QuietScroll>
                  ) : statusSelected ? (
                    <CardSessionStatusDetail
                      kind={statusView.kind}
                      title={t(statusView.titleKey)}
                      summary={t(statusView.summaryKey, statusView.summaryParams)}
                      detail={statusView.detail}
                      usable={statusView.usable}
                      nextStep={statusView.nextStepKey ? t(statusView.nextStepKey) : null}
                      rows={statusView.rows.map((row) => ({
                        label: t(row.labelKey),
                        value: row.value,
                      }))}
                      at={
                        service.state.failure?.since ||
                        service.state.readiness.last_transition_at ||
                        service.state.updated_at
                      }
                    />
                  ) : sessionFrames.loading ? (
                    <PageSkeleton />
                  ) : sessionFrames.selected ? (
                    <FrameDetailPane frame={sessionFrames.selected} insetClassName="px-0 py-0" />
                  ) : (
                    <p className="px-1 py-2 text-sm text-muted-foreground">
                      {sessionFrames.noSession
                        ? t("gatewayFramesEmptyUpstream")
                        : t("gatewayFramesNoFrames")}
                    </p>
                  )}
                </TabsContent>

                <TabsContent value="usage" className="min-h-0 flex-1 overflow-hidden">
                  <QuietScroll className="h-full">
                    <ServiceUsagePane
                      service={service}
                      onOpenHistory={(filter) => {
                        onOpenChange(false)
                        onOpenHistory?.(filter)
                      }}
                    />
                  </QuietScroll>
                </TabsContent>
              </Tabs>
            </aside>
          </div>

          <div className="shrink-0 border-t px-5 py-3.5">
            <DialogFooter className="sm:justify-between">
              <div className="flex flex-col-reverse gap-2 sm:flex-row">
                <Button
                  type="button"
                  variant="outline"
                  disabled={Boolean(busy) || !connected}
                  onClick={() => closeThen(() => onRestart(service))}
                >
                  <RotateCwIcon data-icon="inline-start" />
                  {t("restart")}
                </Button>
                <Button
                  type="button"
                  variant="destructive"
                  className="group/delete"
                  disabled={Boolean(busy)}
                  onClick={() => {
                    if (confirmingDelete) closeThen(() => onDelete(service))
                    else setConfirmingDelete(true)
                  }}
                >
                  <AnimatedTrashIcon data-icon="inline-start" />
                  <span className="relative inline-grid h-5 min-w-8 overflow-hidden text-center">
                    <span
                      className={cn(
                        "col-start-1 row-start-1 transition-transform duration-300 ease-[cubic-bezier(0.32,0.72,0,1)]",
                        confirmingDelete ? "-translate-y-5" : "translate-y-0",
                      )}
                    >
                      {t("delete")}
                    </span>
                    <span
                      className={cn(
                        "col-start-1 row-start-1 translate-y-5 transition-transform duration-300 ease-[cubic-bezier(0.32,0.72,0,1)]",
                        confirmingDelete && "translate-y-0",
                      )}
                    >
                      {t("confirm")}
                    </span>
                  </span>
                </Button>
              </div>
              {showSaveFooter ? (
                <div className="flex flex-col-reverse gap-2 sm:flex-row">
                  <Button type="button" variant="outline" onClick={cancelEditing}>
                    {t("cancel")}
                  </Button>
                  <Button type="submit" disabled={isGatewayTab ? gatewayBusy : submitting}>
                    {(isGatewayTab ? gatewayBusy : submitting) ? (
                      <Spinner data-icon="inline-start" />
                    ) : null}
                    {(isGatewayTab ? gatewayBusy : submitting) ? t("saving") : t("save")}
                  </Button>
                </div>
              ) : (
                <div className="flex flex-wrap items-center justify-end gap-2">
                  <div ref={setLoginTarget} className="contents" />
                  <ServiceConnectionButton
                    busy={busy}
                    instanceId={service.instance_id}
                    state={service.state}
                    size="default"
                    variant="outline"
                    onConnect={() => {
                      setActiveTab("sessions")
                      setStatusSelected(true)
                      setAuthSelected(false)
                      setConnectWatchFromMs(Date.now() - 2_000)
                      void queryClient.invalidateQueries({
                        queryKey: [
                          ...queryKeys.gatewayFrameSessions,
                          "by-instance",
                          service.instance_id,
                        ],
                      })
                      onConnect(service)
                    }}
                    onDisconnect={() => {
                      setConnectWatchFromMs(0)
                      setStatusSelected(true)
                      onDisconnect(service)
                    }}
                  />
                  <Button
                    type="button"
                    variant="outline"
                    onClick={() => closeThen(() => onOpen(service))}
                  >
                    <EyeIcon data-icon="inline-start" />
                    {t("detail")}
                  </Button>
                </div>
              )}
            </DialogFooter>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}
