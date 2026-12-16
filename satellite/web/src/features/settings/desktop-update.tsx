import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react"
import { invoke } from "@tauri-apps/api/core"
import { listen } from "@tauri-apps/api/event"
import { DownloadIcon, RotateCwIcon } from "lucide-react"

import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Switch } from "@/components/ui/switch"
import { SettingsRow } from "@/features/settings/settings-section"
import {
  formatReleaseVersion,
  isDesktopShell,
  useAppVersionLabel,
} from "@/features/settings/updater"
import { useI18n } from "@/lib/i18n-context"
import { formatDateTime } from "@/lib/format"

export type UpdatePhase =
  | "idle"
  | "checking"
  | "latest"
  | "available"
  | "downloading"
  | "ready"
  | "installing"
  | "failed"

export type UpdateFailure =
  | "offline"
  | "timeout"
  | "manifest"
  | "download"
  | "signature"
  | "busy"
  | "backend"
  | "install"
  | "storage"
  | "unsupported"
  | "incomplete"
  | "mismatch"

export type UpdatePreferences = {
  autoCheck: boolean
  autoDownload: boolean
}

export type ReleaseInfo = {
  version: string
  notesZh: string[]
  notesEn: string[]
  publishedAt: string | null
  manualUrl?: string | null
  mirrorUrl?: string | null
}

export type UpdateSnapshot = {
  revision: number
  phase: UpdatePhase
  current: string
  release: ReleaseInfo | null
  received: number
  total: number | null
  preferences: UpdatePreferences
  dismissedVersion: string | null
  lastAttemptMs: number | null
  lastSuccessMs: number | null
  error: UpdateFailure | null
  pendingTarget: string | null
  panelVersion: string | null
  daemonVersion: string | null
  verifying?: boolean
  switchedSource?: boolean
  retry?: "download" | "install" | null
}

export type UpdateAction =
  | { kind: "check" }
  | { kind: "download"; version: string }
  | { kind: "cancel" }
  | { kind: "later"; version: string }
  | { kind: "install"; version: string }
  | { kind: "preferences"; value: UpdatePreferences }

type DesktopUpdateContextValue = {
  snapshot: UpdateSnapshot | null
  unavailable: boolean
  actionError: UpdateFailure | null
  pending: boolean
  detailsOpen: boolean
  setDetailsOpen: (open: boolean) => void
  act: (action: UpdateAction) => Promise<boolean>
}

const DesktopUpdateContext = createContext<DesktopUpdateContextValue | null>(null)

const FAILURE_KEYS: Record<UpdateFailure, string> = {
  offline: "updateErrorOffline",
  timeout: "updateErrorTimeout",
  manifest: "updateErrorManifest",
  download: "updateErrorDownload",
  signature: "updateErrorSignature",
  busy: "updateErrorBusy",
  backend: "updateErrorBackend",
  install: "updateErrorInstall",
  storage: "updateErrorStorage",
  unsupported: "updateErrorUnsupported",
  incomplete: "updateErrorIncomplete",
  mismatch: "updateErrorMismatch",
}

const FAILURES = Object.keys(FAILURE_KEYS) as UpdateFailure[]

export function updateFailureFromUnknown(error: unknown): UpdateFailure {
  const value = (error instanceof Error ? error.message : String(error)).trim().toLowerCase()
  return FAILURES.find((code) => value === code || value.includes(`"${code}"`)) ?? "backend"
}

export function updatePrimaryAction(snapshot: UpdateSnapshot | null): UpdateAction | null {
  if (!snapshot) return null
  const version = snapshot.release?.version
  switch (snapshot.phase) {
    case "idle":
    case "latest":
    case "failed":
      return { kind: "check" }
    case "available":
      return version ? { kind: "download", version } : null
    case "ready":
      return version ? { kind: "install", version } : null
    case "checking":
    case "downloading":
    case "installing":
      return null
  }
}

export function canCancelDownload(snapshot: UpdateSnapshot | null): boolean {
  return snapshot?.phase === "downloading"
}

export function updateRetryAction(snapshot: UpdateSnapshot | null): UpdateAction | null {
  const version = snapshot?.release?.version
  if (!version) return null
  if (snapshot?.retry === "download") return { kind: "download", version }
  if (snapshot?.retry === "install") return { kind: "install", version }
  return null
}

export function updateDownloadPercent(snapshot: UpdateSnapshot): number | null {
  if (snapshot.total == null || snapshot.total <= 0) return null
  return Math.min(100, Math.round((snapshot.received / snapshot.total) * 100))
}

export function shouldShowSidebarUpdate(snapshot: UpdateSnapshot | null): boolean {
  if (!snapshot) return false
  if (snapshot.phase === "downloading" || snapshot.phase === "installing") return true
  if (snapshot.error === "incomplete") return true
  if (snapshot.dismissedVersion && snapshot.dismissedVersion === snapshot.release?.version)
    return false
  return snapshot.phase === "available" || snapshot.phase === "ready" || snapshot.phase === "failed"
}

export function DesktopUpdateProvider({ children }: { children: ReactNode }) {
  const [snapshot, setSnapshot] = useState<UpdateSnapshot | null>(null)
  const [unavailable, setUnavailable] = useState(false)
  const [actionError, setActionError] = useState<UpdateFailure | null>(null)
  const [pending, setPending] = useState(false)
  const [detailsOpen, setDetailsOpen] = useState(false)
  const revisionRef = useRef(-1)

  const acceptSnapshot = useCallback((next: UpdateSnapshot) => {
    if (next.revision <= revisionRef.current) return
    revisionRef.current = next.revision
    setSnapshot(next)
    setActionError(null)
  }, [])

  useEffect(() => {
    if (!isDesktopShell) return
    const url = new URL(window.location.href)
    if (url.searchParams.get("desktopUpdate") !== "1") return
    setDetailsOpen(true)
    url.searchParams.delete("desktopUpdate")
    window.history.replaceState(window.history.state, "", url)
  }, [])

  useEffect(() => {
    if (!isDesktopShell) return
    let disposed = false
    let cleanups: Array<() => void> = []
    const cleanup = () => {
      for (const unlisten of cleanups) unlisten()
      cleanups = []
    }

    async function subscribe() {
      try {
        cleanups.push(
          await listen<UpdateSnapshot>("desktop-update-changed", (event) => {
            if (!disposed) acceptSnapshot(event.payload)
          }),
        )
        cleanups.push(
          await listen("desktop-update-open", () => {
            if (!disposed) setDetailsOpen(true)
          }),
        )
        if (disposed) {
          cleanup()
          return
        }
        // Subscribe first so a change emitted during this read cannot be lost.
        const current = await invoke<UpdateSnapshot>("update_snapshot")
        if (!disposed) acceptSnapshot(current)
      } catch (error) {
        if (!disposed) {
          setUnavailable(true)
          setActionError(updateFailureFromUnknown(error))
        }
      }
    }

    void subscribe()
    return () => {
      disposed = true
      cleanup()
    }
  }, [acceptSnapshot])

  const act = useCallback(
    async (action: UpdateAction) => {
      if (!isDesktopShell || unavailable) return false
      setPending(true)
      setActionError(null)
      try {
        const next = await invoke<UpdateSnapshot>("update_action", { action })
        acceptSnapshot(next)
        return true
      } catch (error) {
        setActionError(updateFailureFromUnknown(error))
        return false
      } finally {
        setPending(false)
      }
    },
    [acceptSnapshot, unavailable],
  )

  const value = useMemo(
    () => ({
      snapshot,
      unavailable,
      actionError,
      pending,
      detailsOpen,
      setDetailsOpen,
      act,
    }),
    [snapshot, unavailable, actionError, pending, detailsOpen, act],
  )

  return <DesktopUpdateContext.Provider value={value}>{children}</DesktopUpdateContext.Provider>
}

export function useDesktopUpdate() {
  const value = useContext(DesktopUpdateContext)
  if (!value) throw new Error("useDesktopUpdate must be used within DesktopUpdateProvider")
  return value
}

function failureText(failure: UpdateFailure, t: ReturnType<typeof useI18n>["t"]) {
  return t(FAILURE_KEYS[failure])
}

function downloadText(snapshot: UpdateSnapshot, t: ReturnType<typeof useI18n>["t"]) {
  if (snapshot.verifying) return t("verifyingUpdate")
  const percent = updateDownloadPercent(snapshot)
  if (percent != null) return t("downloadingUpdate", { progress: `${percent}%` })
  return t("updateDownloadingBytes", {
    bytes: new Intl.NumberFormat().format(snapshot.received),
  })
}

export function updateStatusText(snapshot: UpdateSnapshot, t: ReturnType<typeof useI18n>["t"]) {
  switch (snapshot.phase) {
    case "idle":
      return t("updateNotChecked")
    case "checking":
      return t("checkingForUpdates")
    case "latest":
      return t("upToDate")
    case "available":
      return snapshot.release
        ? t("updateAvailable", { version: formatReleaseVersion(snapshot.release.version) })
        : t("updateNotChecked")
    case "downloading":
      return downloadText(snapshot, t)
    case "ready":
      return t("updateReadyNotice")
    case "installing":
      return t("installingUpdate")
    case "failed":
      return t("updateNeedsAttention")
  }
}

function primaryLabel(action: UpdateAction, t: ReturnType<typeof useI18n>["t"]) {
  switch (action.kind) {
    case "check":
      return t("checkUpdates")
    case "download":
      return t("downloadUpdate")
    case "install":
      return t("restartToUpdate")
    default:
      return t("checkUpdates")
  }
}

function retryLabel(action: UpdateAction, t: ReturnType<typeof useI18n>["t"]) {
  return action.kind === "install" ? t("retryInstall") : t("retryDownload")
}

function releaseUrl(version: string) {
  return /^\d+\.\d+\.\d+$/.test(version)
    ? `https://github.com/ip2a/mcpstore/releases/tag/v${version}`
    : null
}

export function DesktopUpdateSettings() {
  const { t } = useI18n()
  const appVersion = useAppVersionLabel()
  const { snapshot, unavailable, actionError, pending, setDetailsOpen, act } = useDesktopUpdate()
  const primary = updatePrimaryAction(snapshot)
  const error = actionError ?? snapshot?.error ?? null
  const busy =
    snapshot?.phase === "checking" ||
    snapshot?.phase === "downloading" ||
    snapshot?.phase === "installing"

  if (!isDesktopShell) {
    return (
      <div className="rounded-xl border border-border/60 bg-card">
        <div className="flex items-center gap-4 px-4 py-4">
          <img src="/logo.png" alt="" className="size-10 shrink-0 rounded-lg" draggable={false} />
          <div className="min-w-0">
            <div className="text-sm font-semibold text-foreground">mcpstore</div>
            <p className="mt-1 text-xs text-muted-foreground">
              {t("currentVersion", { version: formatReleaseVersion(appVersion) })}
            </p>
          </div>
        </div>
        <div className="border-t border-border/60 px-4 py-3 text-sm text-muted-foreground">
          <p>{t("serverManagedUpdates")}</p>
          <p className="mt-1 text-xs">{t("serverManagedUpdatesDescription")}</p>
        </div>
      </div>
    )
  }

  return (
    <div className="divide-y divide-border/60 rounded-xl border border-border/60 bg-card">
      <div className="flex flex-col gap-4 px-4 py-4 sm:flex-row sm:items-center sm:justify-between">
        <div className="flex min-w-0 items-center gap-4">
          <img src="/logo.png" alt="" className="size-10 shrink-0 rounded-lg" draggable={false} />
          <div className="min-w-0 space-y-1">
            <div className="truncate text-sm font-semibold text-foreground">mcpstore</div>
            <p className="truncate text-xs text-muted-foreground">
              {t("currentVersion", {
                version: formatReleaseVersion(snapshot?.current ?? appVersion),
              })}
            </p>
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {snapshot ? (
            <Button type="button" size="sm" variant="ghost" onClick={() => setDetailsOpen(true)}>
              {t("updateDetails")}
            </Button>
          ) : null}
          <Button
            type="button"
            size="sm"
            disabled={!primary || pending || unavailable}
            onClick={() => primary && void act(primary)}
          >
            {busy ? <RotateCwIcon data-icon="inline-start" className="animate-spin" /> : null}
            {primary
              ? primaryLabel(primary, t)
              : snapshot
                ? updateStatusText(snapshot, t)
                : unavailable
                  ? t("updateUnavailable")
                  : t("updateStatusLoading")}
          </Button>
        </div>
      </div>
      <div className="space-y-1 px-4 py-3 text-xs text-muted-foreground" aria-live="polite">
        <p>
          {snapshot
            ? updateStatusText(snapshot, t)
            : unavailable
              ? t("updateUnavailableDescription")
              : t("updateStatusLoading")}
        </p>
        {snapshot?.lastSuccessMs ? (
          <p>{t("lastSuccessfulCheck", { time: formatDateTime(snapshot.lastSuccessMs) })}</p>
        ) : null}
        {error ? (
          <p className="text-destructive" role="alert">
            {failureText(error, t)}
          </p>
        ) : null}
      </div>
      {snapshot ? (
        <>
          <SettingsRow
            title={t("automaticUpdateChecks")}
            description={t("automaticUpdateChecksDescription")}
          >
            <Switch
              aria-label={t("automaticUpdateChecks")}
              checked={snapshot.preferences.autoCheck}
              disabled={pending || snapshot.phase === "installing"}
              onCheckedChange={(autoCheck) =>
                void act({
                  kind: "preferences",
                  value: {
                    autoCheck,
                    autoDownload: autoCheck ? snapshot.preferences.autoDownload : false,
                  },
                })
              }
            />
          </SettingsRow>
          <SettingsRow
            title={t("automaticUpdateDownloads")}
            description={t("automaticUpdateDownloadsDescription")}
          >
            <Switch
              aria-label={t("automaticUpdateDownloads")}
              checked={snapshot.preferences.autoDownload}
              disabled={
                pending || !snapshot.preferences.autoCheck || snapshot.phase === "installing"
              }
              onCheckedChange={(autoDownload) =>
                void act({
                  kind: "preferences",
                  value: { autoCheck: true, autoDownload },
                })
              }
            />
          </SettingsRow>
        </>
      ) : null}
    </div>
  )
}

export function DesktopUpdateDialog() {
  const { language, t } = useI18n()
  const { snapshot, actionError, pending, detailsOpen, setDetailsOpen, act } = useDesktopUpdate()
  const primary = updatePrimaryAction(snapshot)
  const retry = updateRetryAction(snapshot)
  const error = actionError ?? snapshot?.error ?? null
  const release = snapshot?.release
  const notes = language === "zh" ? release?.notesZh : release?.notesEn
  const allowDirectDownload = error !== "signature" && error !== "manifest"
  const officialUrl = release
    ? releaseUrl(release.version)
    : "https://github.com/ip2a/mcpstore/releases/latest"
  const later =
    release && (snapshot?.phase === "available" || snapshot?.phase === "ready")
      ? { kind: "later" as const, version: release.version }
      : null

  return (
    <Dialog open={detailsOpen} onOpenChange={setDetailsOpen}>
      <DialogContent className="max-h-[85vh] overflow-y-auto sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>{t("desktopUpdate")}</DialogTitle>
          <DialogDescription>{t("desktopUpdateDescription")}</DialogDescription>
        </DialogHeader>
        {snapshot ? (
          <div className="space-y-4">
            <dl className="grid grid-cols-[minmax(0,1fr)_auto] gap-2 text-sm">
              <dt className="text-muted-foreground">{t("updateCurrentVersion")}</dt>
              <dd className="font-mono">{formatReleaseVersion(snapshot.current)}</dd>
              {release ? (
                <>
                  <dt className="text-muted-foreground">{t("updateTargetVersion")}</dt>
                  <dd className="font-mono">{formatReleaseVersion(release.version)}</dd>
                </>
              ) : null}
              {release?.publishedAt ? (
                <>
                  <dt className="text-muted-foreground">{t("updateReleaseDate")}</dt>
                  <dd>{formatDateTime(release.publishedAt)}</dd>
                </>
              ) : null}
              {snapshot.pendingTarget ? (
                <>
                  <dt className="text-muted-foreground">{t("previousInstallTarget")}</dt>
                  <dd className="font-mono">{formatReleaseVersion(snapshot.pendingTarget)}</dd>
                </>
              ) : null}
            </dl>
            <p className="text-sm text-muted-foreground" aria-live="polite">
              {updateStatusText(snapshot, t)}
            </p>
            {snapshot.phase === "downloading" && snapshot.switchedSource ? (
              <p>{t("updateSwitchedSource")}</p>
            ) : null}
            {snapshot.phase === "downloading" ? (
              <progress
                className="h-2 w-full"
                aria-label={downloadText(snapshot, t)}
                max={snapshot.total ?? undefined}
                value={snapshot.verifying || snapshot.total == null ? undefined : snapshot.received}
              />
            ) : null}
            {error ? (
              <div className="space-y-2 rounded-md border border-destructive/30 p-4" role="alert">
                <p className="text-sm text-destructive">{failureText(error, t)}</p>
                {error === "mismatch" ? (
                  <p className="text-xs text-muted-foreground">
                    {t("updateBackendVersions", {
                      panel: formatReleaseVersion(snapshot.panelVersion),
                      daemon: formatReleaseVersion(snapshot.daemonVersion),
                    })}
                  </p>
                ) : null}
                {error === "signature" ? (
                  <p className="text-xs text-muted-foreground">{t("updateSignatureGuidance")}</p>
                ) : null}
              </div>
            ) : null}
            {notes?.length ? (
              <section className="space-y-2">
                <h3 className="text-base font-semibold">{t("updateReleaseNotes")}</h3>
                <ul className="list-disc space-y-2 pl-5 text-sm">
                  {notes.map((note, index) => (
                    <li key={`${index}-${note}`}>{note}</li>
                  ))}
                </ul>
              </section>
            ) : null}
            {officialUrl || release?.manualUrl || release?.mirrorUrl ? (
              <div className="flex flex-wrap gap-x-4 gap-y-1">
                {officialUrl ? (
                  <a
                    href={officialUrl}
                    target="_blank"
                    rel="noreferrer"
                    className="inline-flex items-center gap-2 text-sm text-primary underline-offset-4 hover:underline"
                  >
                    <DownloadIcon className="size-4" aria-hidden="true" />
                    {t("officialUpdateDetails")}
                  </a>
                ) : null}
                {allowDirectDownload && release?.manualUrl ? (
                  <a
                    href={release.manualUrl}
                    target="_blank"
                    rel="noreferrer"
                    className="inline-flex items-center gap-2 text-sm text-primary underline-offset-4 hover:underline"
                  >
                    <DownloadIcon className="size-4" aria-hidden="true" />
                    {t("manualDownload")}
                  </a>
                ) : null}
                {allowDirectDownload && release?.mirrorUrl ? (
                  <a
                    href={release.mirrorUrl}
                    target="_blank"
                    rel="noreferrer"
                    className="inline-flex items-center gap-2 text-sm text-primary underline-offset-4 hover:underline"
                  >
                    <DownloadIcon className="size-4" aria-hidden="true" />
                    {t("mirrorDownload")}
                  </a>
                ) : null}
              </div>
            ) : null}
          </div>
        ) : (
          <p className="text-sm text-muted-foreground">{t("updateStatusLoading")}</p>
        )}
        <DialogFooter className="sm:justify-between">
          <div className="flex gap-2">
            <DialogClose asChild>
              <Button type="button" variant="ghost">
                {t("closeUpdateDetails")}
              </Button>
            </DialogClose>
            {later ? (
              <Button
                type="button"
                variant="outline"
                disabled={pending}
                onClick={() => void act(later).then((ok) => ok && setDetailsOpen(false))}
              >
                {t("skipVersion")}
              </Button>
            ) : null}
          </div>
          <div className="flex gap-2">
            {canCancelDownload(snapshot) ? (
              <Button
                type="button"
                variant="outline"
                disabled={pending}
                onClick={() => void act({ kind: "cancel" })}
              >
                {t("cancelDownload")}
              </Button>
            ) : null}
            {retry ? (
              <Button
                type="button"
                variant="outline"
                disabled={pending}
                onClick={() => void act(retry)}
              >
                {retryLabel(retry, t)}
              </Button>
            ) : null}
            {primary ? (
              <Button type="button" disabled={pending} onClick={() => void act(primary)}>
                {primaryLabel(primary, t)}
              </Button>
            ) : snapshot?.phase === "installing" || snapshot?.phase === "checking" ? (
              <Button type="button" disabled>
                <RotateCwIcon data-icon="inline-start" className="animate-spin" />
                {updateStatusText(snapshot, t)}
              </Button>
            ) : null}
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
