import { useEffect } from "react"
import {
  useIsMutating,
  useMutation,
  useQuery,
  useQueryClient,
  type UseMutationResult,
} from "@tanstack/react-query"
import { ChevronRightIcon } from "lucide-react"
import { toast } from "sonner"
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty"
import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { appApi } from "@/lib/api/client"
import { useEnsureGatewayMutation, useGatewayStatusQuery } from "@/features/clients/queries"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import {
  AlertDialog,
  AlertDialogContent,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogCancel,
  AlertDialogAction,
  AlertDialogTrigger,
} from "@/components/ui/alert-dialog"

import { McpfsPathBrowser } from "@/features/mcpfs/mcpfs-path-browser"
import { PanelCard } from "@/components/shared/panel-card"
import { breadcrumbUppercase, WorkspaceBreadcrumb } from "@/components/shared/workspace-page-header"
import {
  WORKSPACE_LIST_INSET_CLASSNAME,
  WORKSPACE_PANEL_CLASSNAME,
  WORKSPACE_TOOLBAR_CLASSNAME,
} from "@/components/shared/workspace-toolbar"
import { useI18n } from "@/lib/i18n-context"
import { AnimatedTrashIcon } from "@/components/ui/animated-trash-icon"

/** Default publish root for a scope: ~/.mcpstore/mcpfs/<scope>. */
export function mcpfsScopeDirName(scopeId: string): string {
  return scopeId === "store" ? "store" : `agent-${scopeId}`
}

/**
 * One scope's published directory, browsed inside the snapshot: the scope is
 * the root, every entry below is what the last publish or refresh wrote.
 * Files are shown as entries; none of them runs. The surface preview lands
 * here later as another tab.
 *
 * The publish path and its actions sit in the tab toolbar, right-aligned next
 * to the tab strip, so the whole body below is browsing surface.
 */
export function McpfsScopeDetailView({
  scopeId,
  onOpenScope,
}: {
  scopeId: string
  onOpenScope?: () => void
}) {
  const { t } = useI18n()
  const scopeTitle = scopeId === "store" ? t("store") : scopeId
  const { status, busy, manage, published, path, generation } = useScopePublication(scopeId)
  const gateway = useEnsureGatewayMutation()
  const gatewayStatus = useGatewayStatusQuery()
  // Browsing and refresh read the surface back from the gateway; resolve it
  // automatically on entry instead of asking the user to start it first.
  const ensureGatewayForScope = gateway.mutate
  useEffect(() => {
    ensureGatewayForScope(
      scopeId === "store" ? { type: "store" } : { type: "agent", agent_id: scopeId },
    )
    // Only the entry identity may re-trigger the ensure; mutate is stable.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [scopeId, ensureGatewayForScope])
  const gatewayReady = gateway.isSuccess && gatewayStatus.data?.running === true
  const gatewayFailed = gateway.isError

  return (
    <>
      <WorkspaceBreadcrumb
        ariaLabel={t("mcpfs")}
        subtitle={t("mcpfsScopeDescription")}
        crumbs={[
          { label: breadcrumbUppercase(t("navAgents")), onClick: onOpenScope },
          { label: breadcrumbUppercase(scopeTitle), onClick: onOpenScope },
          { label: t("mcpfs") },
        ]}
      />

      <PanelCard className={WORKSPACE_PANEL_CLASSNAME}>
        <div className={WORKSPACE_TOOLBAR_CLASSNAME}>
          {published && path ? (
            <span
              className="min-w-0 flex-1 truncate font-mono text-xs text-muted-foreground"
              title={path}
            >
              {path}
            </span>
          ) : (
            <span className="flex-1" />
          )}
          <div className="flex shrink-0 flex-wrap items-center gap-2">
            <GatewayBadge
              state={gatewayFailed ? "failed" : gatewayReady ? "ready" : "starting"}
              error={gateway.isError ? gateway.error.message : undefined}
              onRetry={() =>
                gateway.mutate(
                  scopeId === "store" ? { type: "store" } : { type: "agent", agent_id: scopeId },
                )
              }
            />
            <ScopeActions scopeId={scopeId} published={published} busy={busy} manage={manage} />
          </div>
        </div>
        <div
          className={`flex min-h-0 flex-1 flex-col overflow-hidden ${WORKSPACE_LIST_INSET_CLASSNAME}`}
        >
          {status.isError ? (
            <div className="flex flex-wrap items-center gap-2 px-1 py-2 text-sm" role="alert">
              <span>
                {t("mcpfsStatusError")}: {status.error.message}
              </span>
              <Button
                size="sm"
                variant="outline"
                disabled={status.isFetching}
                onClick={() => void status.refetch()}
              >
                {t("retry")}
              </Button>
            </div>
          ) : !status.data ? (
            <div className="flex items-center gap-2 px-1 py-2 text-sm" role="status">
              <Spinner />
              {t("loading")}
            </div>
          ) : published ? (
            <McpfsPathBrowser key={generation} scopeId={scopeId} />
          ) : (
            <Empty className="min-h-40">
              <EmptyHeader>
                <EmptyTitle>{t("mcpfsUnpublishedTitle")}</EmptyTitle>
                <EmptyDescription>{t("mcpfsUnpublished")}</EmptyDescription>
              </EmptyHeader>
            </Empty>
          )}
        </div>
      </PanelCard>
    </>
  )
}

export function McpfsScopeEntryRow({ scopeId, onOpen }: { scopeId: string; onOpen: () => void }) {
  return <ScopePublication key={scopeId} scopeId={scopeId} onOpen={onOpen} />
}

type ScopeStatus = { published: boolean; path: string; generation: number | null }
type Action = "publish" | "refresh" | "reset" | "delete"

/** Status query + manage mutation for one scope, shared by every surface. */
function useScopePublication(scopeId: string, onDeleted?: () => void) {
  const { t } = useI18n()
  const client = useQueryClient()
  const status = useQuery({
    queryKey: ["mcpfs", "status", scopeId],
    queryFn: () => appApi<ScopeStatus>(`/mcpfs/status?scope=${encodeURIComponent(scopeId)}`),
  })
  const mutationKey = ["mcpfs", "manage", scopeId]
  const busy = useIsMutating({ mutationKey }) > 0
  const manage = useMutation({
    mutationKey,
    mutationFn: (action: Action) =>
      appApi("/mcpfs/manage", {
        method: "POST",
        body: JSON.stringify({ scope: scopeId, action }),
      }),
    onSuccess: async (_, action) => {
      if (action === "delete") onDeleted?.()
      await client.invalidateQueries({
        queryKey: ["mcpfs"],
        predicate: (q) => q.queryKey[2] === scopeId,
      })
      toast.success(t("mcpfsUpdated"))
    },
    onError: (error) => toast.error(error.message),
  })

  return {
    status,
    busy,
    manage,
    published: status.data?.published ?? false,
    path: status.data?.path,
    generation: status.data?.generation ?? null,
  }
}

type ManageMutation = UseMutationResult<unknown, Error, Action>

/** Gateway readiness for one mcpfs surface: starting / ready / failed. */
function GatewayBadge({
  state,
  error,
  onRetry,
}: {
  state: "starting" | "ready" | "failed"
  error?: string
  onRetry: () => void
}) {
  const { t } = useI18n()
  if (state === "failed") {
    return (
      <Button
        size="sm"
        variant="outline"
        className="text-destructive"
        title={error}
        onClick={onRetry}
      >
        {t("mcpfsGatewayFailed")}
      </Button>
    )
  }
  return (
    <span
      role="status"
      className="flex items-center gap-1.5 whitespace-nowrap text-xs text-muted-foreground"
    >
      {state === "starting" ? (
        <Spinner className="size-3" />
      ) : (
        <span aria-hidden="true" className="size-1.5 rounded-full bg-emerald-500" />
      )}
      {state === "starting" ? t("mcpfsGatewayStarting") : t("mcpfsGatewayReady")}
    </span>
  )
}

/** Publish / refresh / reset / delete controls for one scope's snapshot. */
function ScopeActions({
  scopeId,
  published,
  busy,
  manage,
  compact,
}: {
  scopeId: string
  published: boolean
  busy: boolean
  manage: ManageMutation
  /** Show only the delete button (used in list rows). */
  compact?: boolean
}) {
  const { t } = useI18n()
  return (
    <div className="flex shrink-0 flex-wrap items-center gap-2" aria-busy={busy}>
      {busy && <Spinner aria-label={t("loading")} />}
      {published ? (
        <>
          {!compact && (
            <Button
              size="sm"
              variant="outline"
              disabled={busy}
              onClick={() => manage.mutate("refresh")}
            >
              <RefreshCwSpinIcon data-icon="inline-start" spinning={busy} />
              {t("refresh")}
            </Button>
          )}
          {(compact ? (["delete"] as const) : (["reset", "delete"] as const)).map((action) => (
            <AlertDialog key={action}>
              <AlertDialogTrigger asChild>
                <Button
                  size={compact ? "icon-sm" : "sm"}
                  variant={compact ? "ghost" : "outline"}
                  className={
                    compact ? "group/delete text-destructive hover:text-destructive" : undefined
                  }
                  disabled={busy}
                >
                  {compact ? <AnimatedTrashIcon className="size-3.5" /> : t(action)}
                </Button>
              </AlertDialogTrigger>
              <AlertDialogContent size="sm">
                <AlertDialogHeader>
                  <AlertDialogTitle>
                    {t(action)} · {scopeId}
                  </AlertDialogTitle>
                  <AlertDialogDescription>
                    {t(action === "reset" ? "mcpfsResetConfirm" : "mcpfsDeleteConfirm")}
                  </AlertDialogDescription>
                </AlertDialogHeader>
                <AlertDialogFooter>
                  <AlertDialogCancel>{t("cancel")}</AlertDialogCancel>
                  <AlertDialogAction
                    variant="destructive"
                    disabled={busy}
                    onClick={() => manage.mutate(action)}
                  >
                    {t(action)}
                  </AlertDialogAction>
                </AlertDialogFooter>
              </AlertDialogContent>
            </AlertDialog>
          ))}
        </>
      ) : (
        <Button size="sm" disabled={busy} onClick={() => manage.mutate("publish")}>
          {t("mcpfsPublish")}
        </Button>
      )}
    </div>
  )
}

function ScopePublication({ scopeId, onOpen }: { scopeId: string; onOpen?: () => void }) {
  const { t } = useI18n()
  const { status, busy, manage, published, path } = useScopePublication(scopeId)

  if (status.isError) {
    return (
      <div className="flex flex-wrap items-center gap-2 px-4 py-3 text-sm" role="alert">
        <span>
          {t("mcpfsStatusError")}: {status.error.message}
        </span>
        <Button
          size="sm"
          variant="outline"
          disabled={status.isFetching}
          onClick={() => void status.refetch()}
        >
          {t("retry")}
        </Button>
      </div>
    )
  }
  if (!status.data) {
    return (
      <div className="flex flex-wrap items-center gap-2 px-4 py-3 text-sm" role="status">
        <Spinner />
        {t("loading")}
      </div>
    )
  }
  const actions = (
    <ScopeActions scopeId={scopeId} published={published} busy={busy} manage={manage} compact />
  )
  return (
    <div className="flex items-center justify-between gap-4 px-4 py-3.5">
      <div className="min-w-0 flex-1 space-y-0.5">
        <div className="text-sm leading-snug font-medium">
          {t(published ? "mcpfsScopeRow" : "mcpfsUnpublishedLabel")}
        </div>
        <p className="text-xs leading-normal text-muted-foreground">
          <span className="break-all font-mono">{path}</span>
        </p>
      </div>
      {published ? (
        <div className="flex shrink-0 items-center gap-2">
          {actions}
          <button
            type="button"
            className="flex shrink-0 cursor-pointer items-center"
            disabled={busy}
            onClick={onOpen}
          >
            <ChevronRightIcon className="size-4 text-muted-foreground" />
          </button>
        </div>
      ) : (
        actions
      )}
    </div>
  )
}
