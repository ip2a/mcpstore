import {
  createContext,
  useContext,
  useEffect,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react"
import { createPortal } from "react-dom"
import {
  CopyIcon,
  ExternalLinkIcon,
  KeyRoundIcon,
  LogInIcon,
  LogOutIcon,
  RefreshCwIcon,
  ShieldAlertIcon,
  ShieldXIcon,
  XIcon,
} from "lucide-react"

import { RefreshCwSpinIcon } from "@/components/shared/refresh-cw-spin-icon"
import { toast } from "sonner"

import { openAuthHandoffWindow, openAuthUrlInBrowser } from "@/lib/auth-browser-handoff"
import {
  authHandoffKey,
  clearAuthHandoff,
  clearAuthHandoffError,
  dismissAuthHandoffPrompt,
  getAuthHandoff,
  setAuthHandoffError,
  setAuthHandoffUrl,
  subscribeAuthHandoff,
} from "@/lib/auth-handoff-store"
import { isSafeAuthUrl } from "@/lib/safe-auth-url"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { useServiceAuthQuery } from "@/features/services/queries"
import { SettingsRow, SettingsSection } from "@/features/settings/settings-section"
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
  type AuthTraceStep,
  type ServiceInstance,
  type ToolResultChallenge,
} from "@/lib/api"
import { getSelectedHost } from "@/lib/api/backend"
import { queryKeys } from "@/lib/query-keys"
import { useI18n } from "@/lib/i18n-context"
import { hasExplicitCredentials } from "@/features/services/credential-headers"
import { useQueryClient } from "@tanstack/react-query"
import { FieldCollapsible } from "@/components/shared/field-collapsible"
import { cn } from "@/lib/utils"
import { authFailureHintKey, isAuthFailure } from "@/features/services/auth-failure-hint"
import {
  configToFields,
  isRecord,
  usesKeyring,
  type KeyringCredential,
} from "@/features/services/service-config-draft"

import { translate } from "@/lib/i18n-core"

const SessionCardContext = createContext(false)
type Translate = ReturnType<typeof useI18n>["t"]
const english: Translate = (key, vars) => translate("en", key, vars)

import { effectiveAuthMethod } from "@/features/services/service-display-status"

const KEYRING_MISSING_KEYS: Record<KeyringCredential, string> = {
  secret: "authChallengeKeyringSecretMissing",
  privateKey: "authChallengeKeyringPrivateKeyMissing",
}

/** The i18n key naming the keyring value a machine grant authenticates with
 * but is known not to have; `null` for interactive grants, a stored value,
 * or an unreadable keyring. The exchange cannot succeed without it, so the
 * guidance points at the input instead of offering a login that fails. */
function missingKeyringCredentialKey(
  config: Record<string, unknown>,
  auth: AuthStatusView | undefined,
): string | null {
  const used = usesKeyring(configToFields(config))
  if (used.privateKey && auth?.private_key_stored === false) {
    return KEYRING_MISSING_KEYS.privateKey
  }
  if (used.secret && auth?.client_secret_stored === false) {
    return KEYRING_MISSING_KEYS.secret
  }
  return null
}

/** A non-interactive grant (client credentials, jwt-bearer) has no login:
 * the status says the service is not authenticated instead of asking for a
 * sign-in that does not exist. */
const MACHINE_FLOWS: ReadonlySet<string> = new Set(["client_credentials", "jwt_bearer"])

function authStatusLabel(status: AuthStatus, flow: string | undefined, t: Translate) {
  if (status === "unauthenticated" && flow && MACHINE_FLOWS.has(flow)) {
    return t("authStatusMachineUnauthenticated")
  }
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

  // Flow finished: drop the stale handoff flow artifacts and record the
  // settlement time. "Signed in but the connection was still rejected"
  // guidance reads `last_identity_rejected` (backend) plus this settlement.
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
  compact = false,
}: {
  service?: ServiceInstance
  t: Translate
  authQuery: ReturnType<typeof useServiceAuthQuery>
  auth: AuthStatusView | undefined
  /** Inherit the settings-row subtitle size instead of body text. */
  compact?: boolean
}) {
  const text = compact ? "" : "text-sm"

  if (authQuery.isLoading) {
    return (
      <span className={cn("inline-flex items-center gap-2 text-muted-foreground", text)}>
        <Spinner /> {t("loadingAuthenticationStatus")}
      </span>
    )
  }

  if (authQuery.error || !auth) {
    return (
      <span className={cn("text-destructive", text)}>
        {authQuery.error instanceof Error
          ? authQuery.error.message
          : t("authenticationStatusUnavailable")}
      </span>
    )
  }

  // "not_required" lies for an endpoint that answered a Bearer challenge —
  // on the connection (401) or on a tool result: the service is protected
  // until the user logs in.
  const challenged =
    auth.status === "not_required" &&
    (service?.state?.failure?.code === "connection_auth_required" ||
      auth.tool_result_challenge != null)

  return (
    <span className={cn("inline-flex flex-wrap items-center gap-2", text)}>
      <span>
        {challenged ? t("oauthLoginRequiredState") : authStatusLabel(auth.status, auth.flow, t)}
      </span>
      {auth.flow ? (
        <span className="font-mono text-xs text-muted-foreground">{auth.flow}</span>
      ) : null}
    </span>
  )
}

/** How the auth UI is framed: inside a settings card (rows only, the card
 * provides the frame) or standalone (each block carries its own border). */
type AuthSurface = "card" | "plain"

/** One non-row-shaped block inside the auth card (guidance text, trace) with
 * the same padding and divider rhythm as `SettingsRow`. */
function AuthCardRow({ children }: { children: ReactNode }) {
  return <div className="flex flex-col gap-2 px-4 py-3.5 text-sm">{children}</div>
}

function ServiceAuthHandoffError({
  controller,
  surface,
}: {
  controller: ReturnType<typeof useServiceAuthController>
  surface: AuthSurface
}) {
  const { t, handoffKey, handoff } = controller
  if (!handoff.error) return null
  const hintKey = authFailureHintKey(handoff.error)

  return (
    <div
      className={cn(
        "flex items-start justify-between gap-2 text-sm",
        surface === "card" ? "px-4 py-3.5" : "rounded-md border border-destructive/40 p-3",
      )}
    >
      <div className="flex min-w-0 flex-col gap-1">
        <p role="alert" className="break-words text-destructive">
          {handoff.error}
        </p>
        {hintKey ? <p className="break-words text-muted-foreground">{t(hintKey)}</p> : null}
      </div>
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

/** The failure of the last connection attempt, once it is an authentication
 * matter: the message and, for a failure with a known next step, that step.
 * A 401 challenge is left to the challenge guidance, which is more specific. */
function ServiceAuthFailure({
  service,
  variant = "card",
}: {
  service: ServiceInstance
  /** `row` sits inside a settings card: no nested frame, card padding instead. */
  variant?: "card" | "row"
}) {
  const { t } = useI18n()
  const failure = service.state?.failure
  if (!failure || !isAuthFailure(service) || failure.code === "connection_auth_required") {
    return null
  }
  const hintKey = authFailureHintKey(failure.message)
  return (
    <div
      className={cn(
        "flex flex-col gap-1 text-sm",
        variant === "row" ? "px-4 py-3.5" : "rounded-md border border-destructive/40 p-3",
      )}
    >
      <p role="alert" className="break-words text-destructive">
        {failure.message}
      </p>
      {hintKey ? <p className="break-words text-muted-foreground">{t(hintKey)}</p> : null}
    </div>
  )
}

function ServiceAuthHandoffCard({
  controller,
  surface,
}: {
  controller: ReturnType<typeof useServiceAuthController>
  surface: AuthSurface
}) {
  const { t, auth, handoff, reopenHandoff, copyHandoffUrl } = controller
  if (!handoff.url || auth?.status !== "authorizing") return null

  return (
    <div
      className={cn(
        "flex flex-col gap-2 text-sm",
        surface === "card" ? "px-4 py-3.5" : "rounded-md border p-3",
      )}
    >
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
  surface,
}: {
  service: ServiceInstance
  controller: ReturnType<typeof useServiceAuthController>
  surface: AuthSurface
}) {
  const { t, authQuery, auth, busy, run } = controller

  if (authQuery.isLoading || authQuery.error || !auth) {
    return null
  }

  // The endpoint answered a Bearer challenge but no auth is configured
  // yet: surface the protected state with method-aware guidance
  // (first-login entry lives there).
  if (auth.status === "not_required") {
    return <ProtectedServiceGuidance service={service} controller={controller} surface={surface} />
  }

  const pending = Boolean(busy) || auth.status === "authorizing" || auth.status === "refreshing"
  // Client credentials and jwt-bearer exchange a token without a browser.
  const machine = auth.flow === "client_credentials" || auth.flow === "jwt_bearer"
  const missingKeyring = machine
    ? missingKeyringCredentialKey(service.effective_config, auth)
    : null
  const canLogin = (auth.status === "unauthenticated" || auth.status === "error") && !missingKeyring
  const canRefresh = auth.status === "authenticated"
  const canLogout = auth.status === "authenticated" || auth.status === "scope_upgrade_required"
  const canUpgrade = auth.status === "scope_upgrade_required" && Boolean(auth.required_scope)
  // A 403 insufficient_scope challenge without a scope string still deserves
  // a next step: re-run the interactive login with the configured scopes.
  const canReauthorize = auth.status === "scope_upgrade_required" && !auth.required_scope
  const hasMeta =
    Boolean(auth.scopes?.length) ||
    Boolean(auth.required_scope) ||
    canLogin ||
    canUpgrade ||
    canReauthorize ||
    canRefresh ||
    canLogout ||
    auth.status === "authorizing" ||
    Boolean(missingKeyring)

  if (!hasMeta) return null

  const actions = (
    <div className={cn("flex flex-wrap gap-2", surface === "card" && "justify-end px-4 py-3.5")}>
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
          {t(machine ? "oauthLoginMachine" : "oauthLogin")}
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
      {canReauthorize ? (
        <Button
          size="sm"
          onClick={() => run("reauthorize", () => startInstanceAuthorization(service), true)}
          disabled={pending}
        >
          {busy === "reauthorize" ? (
            <Spinner data-icon="inline-start" />
          ) : (
            <ExternalLinkIcon data-icon="inline-start" />
          )}
          {t("oauthReauthorize")}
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
  )

  if (surface === "card") {
    return (
      <>
        {missingKeyring ? (
          <AuthCardRow>
            <GuidanceLine icon={<KeyRoundIcon className="mt-0.5 size-4 shrink-0" />}>
              {t(missingKeyring)}
            </GuidanceLine>
          </AuthCardRow>
        ) : null}
        {auth.scopes?.length ? (
          <SettingsRow
            title={t("oauthScopes")}
            description={<span className="break-all font-mono">{auth.scopes.join(" ")}</span>}
          />
        ) : null}
        {auth.required_scope ? (
          <SettingsRow
            title={t("oauthRequiredScope")}
            description={<span className="break-all font-mono">{auth.required_scope}</span>}
          />
        ) : null}
        {auth.last_identity_rejected && (canLogin || canReauthorize) ? (
          <AuthCardRow>
            <GuidanceLine
              icon={<ShieldXIcon className="mt-0.5 size-4 shrink-0 text-destructive" />}
            >
              {t("oauthIdentityRejectedAfterLogin")}
            </GuidanceLine>
          </AuthCardRow>
        ) : null}
        {actions}
        <ServiceAuthHandoffError controller={controller} surface="card" />
        <ServiceAuthHandoffCard controller={controller} surface="card" />
        {auth.trace?.length ? (
          <AuthCardRow>
            <AuthTraceList trace={auth.trace} />
          </AuthCardRow>
        ) : null}
      </>
    )
  }

  return (
    <div className="flex flex-col gap-3">
      {missingKeyring ? (
        <GuidanceLine icon={<KeyRoundIcon className="mt-0.5 size-4 shrink-0" />}>
          {t(missingKeyring)}
        </GuidanceLine>
      ) : null}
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
      {auth.last_identity_rejected && (canLogin || canReauthorize) ? (
        <p className="flex items-start gap-2 rounded-md border border-destructive/40 p-3 text-sm text-muted-foreground">
          <ShieldXIcon className="mt-0.5 size-4 shrink-0 text-destructive" />
          {t("oauthIdentityRejectedAfterLogin")}
        </p>
      ) : null}
      {actions}
      <ServiceAuthHandoffError controller={controller} surface="plain" />
      <ServiceAuthHandoffCard controller={controller} surface="plain" />
      {auth.trace?.length ? <AuthTraceList trace={auth.trace} /> : null}
    </div>
  )
}

/** Diagnostic trace of the most recent auth operations, newest last.
 * Endpoints and fixed outcome codes only — the backend never puts provider
 * error text, tokens, or secrets into these steps. */
function AuthTraceList({ trace }: { trace: AuthTraceStep[] }) {
  const { t } = useI18n()
  const formatTime = (tsUnixMs: number) =>
    new Date(tsUnixMs).toLocaleTimeString(undefined, {
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    })

  return (
    <FieldCollapsible title={t("oauthTraceTitle")} defaultOpen={false}>
      <ol className="flex flex-col gap-1 font-mono text-xs text-muted-foreground">
        {trace.map((step, index) => (
          <li key={index} className="flex gap-2">
            <span className="shrink-0 tabular-nums">{formatTime(step.ts_unix_ms)}</span>
            <span className="shrink-0">{step.operation}</span>
            <span
              className={cn(
                "shrink-0",
                step.outcome === "error" ? "text-destructive" : "text-emerald-600",
              )}
            >
              {step.outcome}
            </span>
            <span className="truncate">{[step.step, step.detail].filter(Boolean).join(" ")}</span>
          </li>
        ))}
      </ol>
    </FieldCollapsible>
  )
}

/** Challenge guidance keyed by the user's authentication method intent —
 * the same challenge gets a different fix per method (MCPJam's triage
 * matrix): Auto/OAuth can open an interactive sign-in, None must switch
 * methods, Bearer and machine credentials must be fixed in config, and a
 * login that already completed but still gets rejected is reported
 * distinctly. */
function ProtectedServiceGuidance({
  service,
  controller,
  surface,
}: {
  service: ServiceInstance
  controller: ReturnType<typeof useServiceAuthController>
  surface: AuthSurface
}) {
  const { t, auth, busy, run, handoff } = controller
  const queryClient = useQueryClient()

  // A 401 on the connection, or a protected tool answering its result with
  // `_meta["mcp/www_authenticate"]` (the session stays open).
  const failure = service.state?.failure
  if (failure?.code !== "connection_auth_required" && !auth?.tool_result_challenge) {
    return null
  }

  // Inside the auth card each block is a row of that card; standalone keeps
  // its own inner grouping.
  const frame = (children: ReactNode) =>
    surface === "card" ? (
      <AuthCardRow>{children}</AuthCardRow>
    ) : (
      <div className="flex flex-col gap-3">{children}</div>
    )
  const actionRow = (children: ReactNode) =>
    surface === "card" ? (
      <div className="flex flex-wrap justify-end gap-2 px-4 py-3.5">{children}</div>
    ) : (
      <div className="flex flex-wrap gap-2">{children}</div>
    )

  const method = effectiveAuthMethod(service.effective_config)

  if (method === "none") {
    return frame(
      <>
        {/* A refused tool call, when that is what asked: the method itself
            cannot sign in, so the guidance stays "switch the method". */}
        {auth?.tool_result_challenge ? (
          <SignInReason challenge={auth.tool_result_challenge} />
        ) : null}
        <GuidanceLine icon={<ShieldAlertIcon className="mt-0.5 size-4 shrink-0" />}>
          {t("authChallengeNone")}
        </GuidanceLine>
      </>,
    )
  }

  if (method === "client_credentials" || method === "jwt_bearer") {
    return frame(
      <GuidanceLine icon={<KeyRoundIcon className="mt-0.5 size-4 shrink-0" />}>
        {t(
          missingKeyringCredentialKey(service.effective_config, auth) ??
            "authChallengeMachineCredentials",
        )}
      </GuidanceLine>,
    )
  }

  if (method === "bearer") {
    return frame(
      <GuidanceLine icon={<ShieldAlertIcon className="mt-0.5 size-4 shrink-0" />}>
        {t("authChallengeBearer")}
      </GuidanceLine>,
    )
  }

  if (method === "oauth") {
    const grant = isRecord(service.effective_config) ? service.effective_config.auth : undefined
    if (!isRecord(grant)) {
      return frame(
        <GuidanceLine icon={<ShieldAlertIcon className="mt-0.5 size-4 shrink-0" />}>
          {t("authChallengeOauthNoGrant")}
        </GuidanceLine>,
      )
    }
    return (
      <>
        {frame(
          auth?.last_identity_rejected ? (
            <GuidanceLine
              icon={<ShieldXIcon className="mt-0.5 size-4 shrink-0 text-destructive" />}
            >
              {t("oauthIdentityRejectedAfterLogin")}
            </GuidanceLine>
          ) : (
            <SignInReason challenge={auth?.tool_result_challenge} />
          ),
        )}
        <ServiceAuthHandoffError controller={controller} surface={surface} />
        {actionRow(
          <Button
            size="sm"
            onClick={() =>
              run(
                "login",
                async () => {
                  // Reuse the configured grant exactly; the method intent
                  // stays OAuth. Connect paths never register.
                  await patchServiceScopeAuth({
                    serviceName: service.service_name,
                    scope: service.scope,
                    auth: grant,
                    authMethod: "oauth",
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
          </Button>,
        )}
      </>
    )
  }

  // Auto: sign-in is offered unless explicit credential headers were already
  // rejected (fix them instead) or the user dismissed the prompt.
  if (hasExplicitCredentials(service.effective_config) && busy !== "login" && !handoff.error) {
    return frame(
      <GuidanceLine icon={<ShieldAlertIcon className="mt-0.5 size-4 shrink-0" />}>
        {t("oauthStaticHeaderRejected")}
      </GuidanceLine>,
    )
  }

  const loginActions = (
    <LoginActions>
      <Button
        type="button"
        variant={handoff.dismissedAt ? "outline" : "default"}
        onClick={() =>
          run(
            "login",
            async () => {
              // The click is the opt-in: persist the Auto-resolved grant
              // (pre-registered client when configured, else dynamic
              // registration) via the auth-only scope patch — the method
              // intent stays Auto — then start the browser login.
              await patchServiceScopeAuth({
                serviceName: service.service_name,
                scope: service.scope,
                auth:
                  isRecord(service.effective_config) && isRecord(service.effective_config.auth)
                    ? { ...service.effective_config.auth }
                    : { type: "oauth_authorization_code" },
                authMethod: "auto",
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
      {!handoff.dismissedAt && (
        <Button
          type="button"
          variant="ghost"
          disabled={Boolean(busy)}
          onClick={() => dismissAuthHandoffPrompt(controller.handoffKey)}
        >
          {t("authChallengeNotNow")}
        </Button>
      )}
    </LoginActions>
  )

  if (handoff.dismissedAt) {
    return frame(
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-muted-foreground">{t("authChallengeDismissed")}</span>
        {loginActions}
      </div>,
    )
  }

  return (
    <>
      {frame(
        auth?.last_identity_rejected ? (
          <GuidanceLine icon={<ShieldXIcon className="mt-0.5 size-4 shrink-0 text-destructive" />}>
            {t("oauthIdentityRejectedAfterLogin")}
          </GuidanceLine>
        ) : (
          <SignInReason challenge={auth?.tool_result_challenge} />
        ),
      )}
      <ServiceAuthHandoffError controller={controller} surface={surface} />
      {actionRow(loginActions)}
    </>
  )
}

export const LoginActionsTarget = createContext<HTMLElement | null>(null)

function LoginActions({ children }: { children: ReactNode }) {
  const target = useContext(LoginActionsTarget)
  return target ? (
    createPortal(children, target)
  ) : (
    <div className="flex flex-wrap gap-2">{children}</div>
  )
}

/** Why a sign-in is needed. For a challenge carried by a tool result (the
 * session stays open): the call that was refused and the scope it needs — and
 * that mcpstore does not replay the call, the user runs it again. Otherwise
 * the endpoint refused the connection itself. */
function SignInReason({ challenge }: { challenge: ToolResultChallenge | null | undefined }) {
  const locale = useI18n()
  const t = useContext(SessionCardContext) ? english : locale.t
  if (!challenge) {
    return <p className="text-sm text-muted-foreground">{t("oauthBrowserLoginRequired")}</p>
  }
  return (
    <p className="break-words text-sm text-muted-foreground">
      {challenge.scope
        ? t("oauthToolResultChallengeScope", { tool: challenge.tool, scope: challenge.scope })
        : t("oauthToolResultChallenge", { tool: challenge.tool })}
    </p>
  )
}

function GuidanceLine({ icon, children }: { icon: ReactNode; children: ReactNode }) {
  return (
    <p className="flex items-start gap-2 text-sm text-muted-foreground">
      {icon}
      <span className="break-words">{children}</span>
    </p>
  )
}

/** The auth block as its own settings card — same section title + bordered
 * row card as the neighboring sections, so authentication reads as a peer
 * of Connection rather than a stray stack of bordered boxes. */
export function ServiceAuthSection({ service }: { service: ServiceInstance }) {
  const controller = useServiceAuthController(service)
  const { t, auth, authQuery } = controller

  // Nothing to act on: the endpoint never asked for auth and the last attempt
  // did not fail on identity. A card whose only row says "not required" is noise.
  const challenged =
    service.state?.failure?.code === "connection_auth_required" ||
    auth?.tool_result_challenge != null ||
    isAuthFailure(service)
  if (authQuery.isSuccess && auth?.status === "not_required" && !challenged) return null

  return (
    <SettingsSection title={t("authentication")}>
      <SettingsRow
        title={t("status")}
        description={<ServiceAuthStatusView service={service} {...controller} compact />}
      />
      <ServiceAuthFailure service={service} variant="row" />
      <ServiceAuthActionsView service={service} controller={controller} surface="card" />
    </SettingsSection>
  )
}

export function ServiceAuthPanel({
  service,
  sessionCard = false,
}: {
  service: ServiceInstance
  sessionCard?: boolean
}) {
  const controller = useServiceAuthController(service)

  return (
    <SessionCardContext.Provider value={sessionCard}>
      <div className={sessionCard ? "flex flex-col gap-0.5 text-xs" : "flex flex-col gap-3"}>
        <ServiceAuthStatusView
          service={service}
          {...controller}
          compact={sessionCard}
          t={sessionCard ? english : controller.t}
        />
        <ServiceAuthFailure service={service} />
        <ServiceAuthActionsView service={service} controller={controller} surface="plain" />
      </div>
    </SessionCardContext.Provider>
  )
}
