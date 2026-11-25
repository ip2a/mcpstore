import { PuzzleIcon } from "lucide-react"

import { BasicCard, basicCardIconClassName } from "@/components/shared/basic-card"
import { Button } from "@/components/ui/button"
import { appApiUrl } from "@/lib/api/client"
import type { DetectHit } from "@/lib/api/plugins"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

export type PluginKind = "service" | "agent"

export type PluginItem = {
  id: string
  name: string
  title: string
  description: string
  version: string
  author: string
  installed: boolean
  kind: PluginKind
  updateAvailable?: boolean
  /** Live detection hit on this machine — probed for installed entries too. */
  detect?: DetectHit | null
  /** Icon file name when the upstream ships one; served from disk once installed. */
  icon?: string | null
}

export function PluginListCard({
  busy = false,
  className,
  onInstall,
  onUpdate,
  plugin,
}: {
  busy?: boolean
  className?: string
  onInstall?: (id: string) => void
  onUpdate?: (id: string) => void
  plugin: PluginItem
}) {
  const { t } = useI18n()
  const displayName = plugin.title.trim() || plugin.name
  const updateAvailable = Boolean(plugin.updateAvailable)
  const description = plugin.description.trim()
  const statusText = plugin.installed
    ? updateAvailable
      ? t("clientPluginUpdateAvailable", { version: plugin.version })
      : t("clientPluginInstalled")
    : t("clientPluginInstall")
  const canInstall = Boolean(onInstall) && !plugin.installed
  const canUpdate = Boolean(onUpdate) && plugin.installed && updateAvailable

  return (
    <BasicCard
      className={className}
      icon={
        plugin.kind === "agent" && plugin.installed && plugin.icon ? (
          <img
            src={appApiUrl(`/plugins/${plugin.id}/icon`)}
            alt=""
            className={basicCardIconClassName}
            aria-hidden
          />
        ) : plugin.kind === "service" ? (
          <PuzzleIcon className={basicCardIconClassName} aria-hidden />
        ) : undefined
      }
      title={displayName}
      subtitle={
        <>
          <span
            className={cn(
              "size-1.5 shrink-0 rounded-full",
              plugin.installed
                ? updateAvailable
                  ? "bg-amber-500"
                  : "bg-emerald-500"
                : "bg-muted-foreground/40",
            )}
          />
          <span className="truncate">{statusText}</span>
        </>
      }
      action={
        plugin.installed ? (
          <Button
            size="sm"
            variant="outline"
            className="shrink-0"
            disabled={busy || !canUpdate}
            onClick={() => onUpdate?.(plugin.id)}
          >
            {updateAvailable ? t("clientPluginUpdate") : t("clientPluginInstalled")}
          </Button>
        ) : (
          <Button
            size="sm"
            className="shrink-0"
            disabled={busy || !canInstall}
            onClick={() => onInstall?.(plugin.id)}
          >
            {t("clientPluginInstall")}
          </Button>
        )
      }
      body={
        <>
          <p className="line-clamp-2">{description || t("noDescription")}</p>
          {plugin.kind === "agent" ? (
            <p className="mt-1 truncate font-mono text-xs text-muted-foreground/80">
              {plugin.detect
                ? t("clientPluginDetectedHere", { path: plugin.detect.path })
                : t("clientPluginNotDetectedHere")}
            </p>
          ) : null}
        </>
      }
      footer={
        plugin.version ? (
          <p className="truncate font-mono tabular-nums">{plugin.version}</p>
        ) : undefined
      }
    />
  )
}
