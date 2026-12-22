import { useEffect, useState } from "react"
import { invoke } from "@tauri-apps/api/core"
import { RotateCcwClockIcon } from "lucide-react"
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
      {t("reset")}
    </Button>
  )
}
