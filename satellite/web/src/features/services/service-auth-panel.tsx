import { useEffect, useState, useSyncExternalStore, type ReactNode } from "react"
import {
  CopyIcon,
  ExternalLinkIcon,
  LogInIcon,
  LogOutIcon,
  RefreshCwIcon,
  ShieldAlertIcon,
  XIcon,
} from "lucide-react"

import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { toast } from "sonner"

import { openAuthHandoffWindow, openAuthUrlInBrowser } from "@/lib/auth-browser-handoff"
import {
  authHandoffKey,
  clearAuthHandoff,
  clearAuthHandoffError,
  getAuthHandoff,
  setAuthHandoffError,
  setAuthHandoffUrl,
  subscribeAuthHandoff,
} from "@/lib/auth-handoff-store"
import { isSafeAuthUrl } from "@/lib/safe-auth-url"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { useServiceAuthQuery } from "@/features/services/queries"
import { isDesktopShell } from "@/features/settings/updater"
import {
  logoutInstanceAuthorization,
  patchServiceScopeAuth,
  refreshInstanceAuthorization,
  startInstanceAuthorization,
  upgradeInstanceAuthorizationScope,
  type AuthOperationResult,
  type AuthStatus,
  type AuthStatusView,
  type ServiceInstance,
} from "@/lib/api"
import { getSelectedHost } from "@/lib/api/backend"
import { queryKeys } from "@/lib/query-keys"
import { useI18n } from "@/lib/i18n-context"
import { hasExplicitCredentials } from "@/features/services/credential-headers"
import { useQueryClient } from "@tanstack/react-query"

type Translate = ReturnType<typeof useI18n>["t"]

function authStatusLabel(status: AuthStatus, t: Translate) {
  const labels: Record<AuthStatus, string> = {
    not_required: t("authStatusNotRequired"),
    unauthenticated: t("authStatusUnauthenticated"),
    authorizing: t("authStatusAuthorizing"),
    authenticated: t("authStatusAuthenticated"),
    refreshing: t("authStatusRefreshing"),
    scope_upgrade_required: t("authStatusScopeUpgradeRequired"),
    error: t("authStatusError"),
  }
  return labels[status]
}

function useServiceAuthController(service: ServiceInstance) {
  const { t } = useI18n()
  const authQuery = useServiceAuthQuery(service)
  const [busy, setBusy] = useState<string | null>(null)
  const auth = authQuery.data

  // Handoff URL and the last auth/start error live in a durable store so the
  // auth patch + instance invalidations in the first-login flow cannot drop
  // them by remounting the panel mid-flow.
  const handoffKey = authHandoffKey(service, getSelectedHost())
  const handoff = useSyncExternalStore(subscribeAuthHandoff, () => getAuthHandoff(handoffKey))

  useEffect(() => {
    if (auth?.status !== "authorizing" && auth?.status !== "refreshing") return
    const timer = window.setInterval(() => void authQuery.refetch(), 1500)
    return () => window.clearInterval(timer)
  }, [auth?.status, authQuery.refetch])

  // Flow finished: drop the stale handoff entry. Only "authenticated" clears —
  // "not_required" can still be reported while a just-started flow is settling,
  // and clearing there would race away a freshly stored URL.
  useEffect(() => {
    if (auth?.status === "authenticated") {
      clearAuthHandoff(handoffKey)
    }
  }, [auth?.status, handoffKey])

  async function run(
    label: string,
    action: () => Promise<AuthOperationResult>,
    expectsAuthorizationUrl = false,
  ) {
    // Desktop opens the system browser after the URL arrives (nothing to
    // pre-open); web pre-opens the popup inside this user gesture so blockers
    // allow the later navigation. The popup immediately shows a placeholder,
    // never a blank window.
    const handoffWindow =
      expectsAuthorizationUrl && !isDesktopShell
        ? openAuthHandoffWindow(t("oauthPreparingPage"))
        : null

    setBusy(label)
    clearAuthHandoffError(handoffKey)
    try {
      const result = await action()
      await authQuery.refetch()
      const rawUrl = result.authorization?.authorization_url
      if (rawUrl) {
        if (!isSafeAuthUrl(rawUrl)) {
          throw new Error(t("oauthInvalidAuthorizationUrl"))
        }
        // Store write survives any remount triggered by the auth patch /
        // invalidations, so the handoff card keeps rendering.
        setAuthHandoffUrl(handoffKey, rawUrl)
        if (isDesktopShell) {
          if (!(await openAuthUrlInBrowser(rawUrl))) {
            toast.error(t("oauthOpenBrowserFailed"))
          }
        } else if (handoffWindow) {
          handoffWindow.navigate(rawUrl)
        } else {
          toast.warning(t("oauthPopupBlocked"))
        }
      } else {
        handoffWindow?.close()
        clearAuthHandoff(handoffKey)
      }
    } catch (error) {
      handoffWindow?.close()
      // Durable inline error (e.g. a 400 from the auth patch or auth/start):
      // a toast alone disappears before the user can read or retry it.
      const message = error instanceof Error ? error.message : t("oauthActionFailed")
      setAuthHandoffError(handoffKey, message)
      toast.error(message)
      await authQuery.refetch()
    } finally {
      setBusy(null)
    }
  }

  async function reopenHandoff() {
    const url = getAuthHandoff(handoffKey).url
    if (!url) return
    if (!(await openAuthUrlInBrowser(url))) {
      toast.warning(t("oauthPopupBlocked"))
    }
  }

  async function copyHandoffUrl() {
    const url = getAuthHandoff(handoffKey).url
    if (!url) return
    try {
      await navigator.clipboard.writeText(url)
      toast.success(t("oauthHandoffCopied"))
    } catch {
      toast.error(t("oauthHandoffCopyFailed"))
    }
  }

  return { t, authQuery, auth, busy, handoffKey, handoff, run, reopenHandoff, copyHandoffUrl }
}

function ServiceAuthStatusView({
  service,
  t,
  authQuery,
  auth,
}: {
  service?: ServiceInstance
  t: Translate
  authQuery: ReturnType<typeof useServiceAuthQuery>
  auth: AuthStatusView | undefined
}) {
  if (authQuery.isLoading) {
    return (
      <span className="inline-flex items-center gap-2 text-sm text-muted-foreground">
        <Spinner /> {t("loadingAuthenticationStatus")}
      </span>
    )
  }

  if (authQuery.error || !auth) {
    return (
      <span className="text-sm text-destructive">
        {authQuery.error instanceof Error
          ? authQuery.error.message
          : t("authenticationStatusUnavailable")}
      </span>
    )
  }

  // "not_required" lies for an endpoint that just answered 401 + Bearer
  // challenge: the service is protected until the user logs in.
  const challenged =
    auth.status === "not_required" && service?.state?.failure?.code === "connection_auth_required"

  return (
    <span className="inline-flex flex-wrap items-center gap-2 text-sm">
      <span>{challenged ? t("oauthLoginRequiredState") : authStatusLabel(auth.status, t)}</span>
      {auth.flow ? (
        <span className="font-mono text-xs text-muted-foreground">{auth.flow}</span>
      ) : null}
    </span>
  )
}

function ServiceAuthHandoffError({
  controller,
}: {
  controller: ReturnType<typeof useServiceAuthController>
}) {
  const { t, handoffKey, handoff } = controller
  if (!handoff.error) return null

  return (
    <div className="flex items-start justify-between gap-2 rounded-md border border-destructive/40 p-3 text-sm">
      <p role="alert" className="break-words text-destructive">
        {handoff.error}
      </p>
      <Button
        size="icon-xs"
        variant="ghost"
        aria-label={t("oauthHandoffDismiss")}
        onClick={() => clearAuthHandoffError(handoffKey)}
      >
        <XIcon />
      </Button>
    </div>
  )
}

function ServiceAuthHandoffCard({
  controller,
}: {
  controller: ReturnType<typeof useServiceAuthController>
}) {
  const { t, auth, handoff, reopenHandoff, copyHandoffUrl } = controller
  if (!handoff.url || auth?.status !== "authorizing") return null

  return (
    <div className="flex flex-col gap-2 rounded-md border p-3 text-sm">
      <p className="text-muted-foreground">{t("oauthHandoffHint")}</p>
      <p className="min-w-0 break-all font-mono text-xs">
        <a
          href={handoff.url}
          target="_blank"
          rel="noopener noreferrer"
          className="text-foreground underline underline-offset-2"
          onClick={(event) => {
            // Uniform open path so failures surface as a visible toast on
            // both shells; href stays for right-click / middle-click.
            event.preventDefault()
            void reopenHandoff()
          }}
        >
          {handoff.url}
        </a>
      </p>
      <div className="flex flex-wrap gap-2">
        <Button size="sm" variant="outline" onClick={() => void reopenHandoff()}>
          <ExternalLinkIcon data-icon="inline-start" />
          {t("oauthHandoffReopen")}
        </Button>
        <Button size="sm" variant="outline" onClick={() => void copyHandoffUrl()}>
          <CopyIcon data-icon="inline-start" />
          {t("oauthHandoffCopy")}
        </Button>
      </div>
    </div>
  )
}

function ServiceAuthActionsView({
  service,
  controller,
}: {
  service: ServiceInstance
  controller: ReturnType<typeof useServiceAuthController>
}) {
  const { t, authQuery, auth, busy, run } = controller

  if (authQuery.isLoading || authQuery.error || !auth) {
    return null
  }

  // The endpoint rejected the connection with a Bearer challenge but no auth
  // is configured yet: surface the protected state and let the user opt in to
  // a browser login (dynamic registration). This is the first-login entry.
  if (auth.status === "not_required") {
    return <ProtectedServiceLogin service={service} controller={controller} />
  }

  const pending = Boolean(busy) || auth.status === "authorizing" || auth.status === "refreshing"
  const canLogin = auth.status === "unauthenticated" || auth.status === "error"
  const canRefresh = auth.status === "authenticated"
  const canLogout = auth.status === "authenticated" || auth.status === "scope_upgrade_required"
  const canUpgrade = auth.status === "scope_upgrade_required" && Boolean(auth.required_scope)
  const hasMeta =
    Boolean(auth.scopes?.length) ||
    Boolean(auth.required_scope) ||
    canLogin ||
    canUpgrade ||
    canRefresh ||
    canLogout ||
    auth.status === "authorizing"

  if (!hasMeta) return null

  return (
    <div className="flex flex-col gap-3">
      {auth.scopes?.length ? (
        <p className="break-words text-sm text-muted-foreground">
          {t("oauthScopes")}: <span className="font-mono">{auth.scopes.join(" ")}</span>
        </p>
      ) : null}
      {auth.required_scope ? (
        <p className="break-words text-sm text-muted-foreground">
          {t("oauthRequiredScope")}: <span className="font-mono">{auth.required_scope}</span>
        </p>
      ) : null}
      <div className="flex flex-wrap gap-2">
        {canLogin ? (
          <Button
            size="sm"
            onClick={() => run("login", () => startInstanceAuthorization(service), true)}
            disabled={pending}
          >
            {busy === "login" ? (
              <Spinner data-icon="inline-start" />
            ) : (
              <LogInIcon data-icon="inline-start" />
            )}
            {t("oauthLogin")}
          </Button>
        ) : null}
        {canUpgrade ? (
          <Button
            size="sm"
            onClick={() =>
              run(
                "scope",
                () => upgradeInstanceAuthorizationScope(service, auth.required_scope!),
                true,
              )
            }
            disabled={pending}
          >
            {busy === "scope" ? (
              <Spinner data-icon="inline-start" />
            ) : (
              <ExternalLinkIcon data-icon="inline-start" />
            )}
            {t("oauthUpgradeScope")}
          </Button>
        ) : null}
        {canRefresh ? (
          <Button
            size="sm"
            variant="outline"
            onClick={() => run("refresh", () => refreshInstanceAuthorization(service))}
            disabled={pending}
          >
            {busy === "refresh" ? (
              <Spinner data-icon="inline-start" />
            ) : (
              <RefreshCwIcon data-icon="inline-start" />
            )}
            {t("refreshAuthorization")}
          </Button>
        ) : null}
        {canLogout ? (
          <Button
            size="sm"
            variant="outline"
            onClick={() => run("logout", () => logoutInstanceAuthorization(service))}
            disabled={pending}
          >
            {busy === "logout" ? (
              <Spinner data-icon="inline-start" />
            ) : (
              <LogOutIcon data-icon="inline-start" />
            )}
            {t("oauthLogout")}
          </Button>
        ) : null}
        {auth.status === "authorizing" ? (
          <Button
            size="sm"
            variant="outline"
            onClick={() => authQuery.refetch()}
            disabled={Boolean(busy)}
          >
            <RefreshCwSpinIcon data-icon="inline-start" spinning={authQuery.isFetching} />
            {t("refreshAuthorizationStatus")}
          </Button>
        ) : null}
      </div>
      <ServiceAuthHandoffError controller={controller} />
      <ServiceAuthHandoffCard controller={controller} />
    </div>
  )
}

/** Header names whose values are credentials (bearer tokens, cookies, API
 * keys). Matched case-insensitively against configured request headers to
 * decide whether a service already carries explicit credentials. Ordinary
 * business headers (trace ids, content types, ...) are not credentials and
 * never block the first-login pathway. */
/** First-login entry for URL-only services whose endpoint answered 401 + Bearer challenge. */
function ProtectedServiceLogin({
  service,
  controller,
}: {
  service: ServiceInstance
  controller: ReturnType<typeof useServiceAuthController>
}) {
  const { t, busy, run, handoff } = controller
  const queryClient = useQueryClient()

  const failure = service.state?.failure
  if (failure?.code !== "connection_auth_required") return null

  // Explicit credentials (auth config or a credential header) were rejected:
  // show fix-credentials guidance only — no button, no automatic account.
  // Exception: the login this panel itself started is still in flight (the
  // auth patch has landed but the status has not flipped to authorizing
  // yet) — keep the login view instead of flashing "credentials rejected".
  if (hasExplicitCredentials(service.effective_config) && busy !== "login" && !handoff.error) {
    return (
      <p className="flex items-start gap-2 text-sm text-muted-foreground">
        <ShieldAlertIcon className="mt-0.5 size-4 shrink-0" />
        {t("oauthStaticHeaderRejected")}
      </p>
    )
  }

  return (
    <div className="flex flex-col gap-3">
      <p className="text-sm text-muted-foreground">{t("oauthBrowserLoginRequired")}</p>
      <ServiceAuthHandoffError controller={controller} />
      <div className="flex flex-wrap gap-2">
        <Button
          size="sm"
          onClick={() =>
            run(
              "login",
              async () => {
                // The click is the opt-in: persist the dynamic-registration
                // auth config via the auth-only scope patch (other scope
                // settings survive), then start the browser login. Connect
                // paths never register.
                await patchServiceScopeAuth({
                  serviceName: service.service_name,
                  scope: service.scope,
                  auth: { type: "oauth_authorization_code", client_registration: "dynamic" },
                })
                void queryClient.invalidateQueries({ queryKey: queryKeys.instance(service) })
                return startInstanceAuthorization(service)
              },
              true,
            )
          }
          disabled={Boolean(busy)}
        >
          {busy === "login" ? (
            <Spinner data-icon="inline-start" />
          ) : (
            <LogInIcon data-icon="inline-start" />
          )}
          {t("oauthBrowserLogin")}
        </Button>
      </div>
    </div>
  )
}

export function ServiceAuthConnectionFields({
  service,
  render,
}: {
  service: ServiceInstance
  render: (parts: { statusField: ReactNode; actions: ReactNode }) => ReactNode
}) {
  const controller = useServiceAuthController(service)
  const { t } = controller

  return render({
    statusField: (
      <div className="grid gap-1">
        <dt className="font-mono text-xs uppercase text-muted-foreground">{t("authentication")}</dt>
        <dd className="text-sm">
          <ServiceAuthStatusView service={service} {...controller} />
        </dd>
      </div>
    ),
    actions: <ServiceAuthActionsView service={service} controller={controller} />,
  })
}

export function ServiceAuthPanel({ service }: { service: ServiceInstance }) {
  const controller = useServiceAuthController(service)

  return (
    <div className="flex flex-col gap-3">
      <ServiceAuthStatusView service={service} {...controller} />
      <ServiceAuthActionsView service={service} controller={controller} />
    </div>
  )
}
