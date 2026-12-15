import { useCallback, useEffect, useState } from "react"
import { invoke } from "@tauri-apps/api/core"
import { check, type Update } from "@tauri-apps/plugin-updater"
import { relaunch } from "@tauri-apps/plugin-process"
import { DownloadIcon, RotateCcwClockIcon, RotateCwIcon } from "lucide-react"
import { toast } from "sonner"

import { SIDEBAR_RESET_EVENT } from "@/components/layout/use-elastic-sidebar-width"
import { Button } from "@/components/ui/button"
import { useI18n } from "@/lib/i18n-context"

export const isDesktopShell = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window

export async function resetDefaultWindowSize() {
  await invoke("reset_default_window_size")
  window.dispatchEvent(new CustomEvent(SIDEBAR_RESET_EVENT))
}

export function useAppVersionLabel() {
  const [version, setVersion] = useState<string | null>(null)

  useEffect(() => {
    if (isDesktopShell) {
      void import("@tauri-apps/api/app")
        .then(({ getVersion }) => getVersion())
        .then(setVersion)
        .catch(() => setVersion(null))
      return
    }
    setVersion(typeof __WEB_APP_VERSION__ === "string" ? __WEB_APP_VERSION__ : null)
  }, [])

  return version
}

export function formatReleaseVersion(version: string | null | undefined) {
  if (!version) return "-"
  return version.startsWith("v") ? version : `v${version}`
}

export type UpdaterPhase = "idle" | "checking" | "downloading" | "ready" | "latest"

export function useAppUpdater() {
  const { t } = useI18n()
  const [phase, setPhase] = useState<UpdaterPhase>("idle")
  const [progress, setProgress] = useState(0)
  const [update, setUpdate] = useState<Update | null>(null)

  const checkForUpdate = useCallback(async () => {
    setPhase("checking")
    setProgress(0)
    if (!isDesktopShell) {
      // Web/dev builds have no Tauri updater — treat current package as latest.
      setPhase("latest")
      toast.success(t("upToDate"))
      return
    }
    try {
      const result = await check()
      if (result == null) {
        setPhase("latest")
        toast.success(t("upToDate"))
        return
      }
      setUpdate(result)
      setPhase("downloading")
      let total = 0
      let received = 0
      await result.downloadAndInstall((event) => {
        if (event.event === "Started" && event.data.contentLength != null)
          total = event.data.contentLength
        if (event.event === "Progress" && total > 0) {
          received += event.data.chunkLength
          setProgress(Math.min(100, Math.round((received / total) * 100)))
        }
      })
      setPhase("ready")
      toast.success(t("updateDownloaded"))
    } catch (error) {
      setPhase("idle")
      toast.error(
        t("updateCheckFailed", { error: error instanceof Error ? error.message : String(error) }),
      )
    }
  }, [t])

  const restartToUpdate = useCallback(() => {
    void relaunch()
  }, [])

  return { phase, progress, version: update?.version ?? null, checkForUpdate, restartToUpdate }
}

export function UpdateButton({
  phase,
  progress,
  onCheck,
  onRestart,
}: {
  phase: UpdaterPhase
  progress: number
  onCheck: () => void
  onRestart: () => void
}) {
  const { t } = useI18n()
  if (phase === "ready") {
    return (
      <Button type="button" size="sm" onClick={onRestart}>
        <RotateCwIcon data-icon="inline-start" />
        {t("restartToUpdate")}
      </Button>
    )
  }
  return (
    <Button type="button" size="sm" variant="outline" disabled={phase !== "idle"} onClick={onCheck}>
      {phase !== "idle" ? (
        <RotateCwIcon data-icon="inline-start" className="animate-spin" />
      ) : (
        <DownloadIcon data-icon="inline-start" />
      )}
      {phase === "downloading"
        ? t("downloadingUpdate", { progress: `${progress}%` })
        : t("checkUpdates")}
    </Button>
  )
}

export function ResetWindowSizeButton() {
  const { t } = useI18n()
  const [pending, setPending] = useState(false)

  return (
    <Button
      type="button"
      size="sm"
      variant="ghost"
      disabled={pending}
      title={t("resetDefaultWindowSizeDescription")}
      onClick={() => {
        setPending(true)
        void resetDefaultWindowSize()
          .then(() => toast.success(t("resetDefaultWindowSizeDone")))
          .catch((error) =>
            toast.error(
              t("resetDefaultWindowSizeFailed", {
                error: error instanceof Error ? error.message : String(error),
              }),
            ),
          )
          .finally(() => setPending(false))
      }}
    >
      <RotateCcwClockIcon
        data-icon="inline-start"
        className={pending ? "animate-spin" : undefined}
      />
    </Button>
  )
}
