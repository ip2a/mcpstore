import { useState } from "react"
import {
  BadgeCheckIcon,
  CheckCheckIcon,
  DownloadIcon,
  PuzzleIcon,
  TerminalIcon,
} from "lucide-react"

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
  /** Publisher / market source shown under the title. */
  author: string
  installed: boolean
  kind: PluginKind
  updateAvailable?: boolean
  /** Live agent detection on this machine (discover rules), not plugin install state. */
  detect?: DetectHit | null
  /** Unexpanded discover template from plugin rules when nothing is detected. */
  discoverPath?: string | null
  /** Icon file name when the upstream ships one; served from disk once installed. */
  icon?: string | null
  /** Absolute market icon URL when the catalog ships one; usable before install. */
  iconUrl?: string | null
  /** Catalog plugin_version (may differ from installed). */
  marketVersion?: string | null
  /** Installed plugin_version when present on disk. */
  installedVersion?: string | null
  enabled?: boolean | null
  error?: string | null
  specVersion?: number | null
  catalogFetchedAt?: string | null
  lastDetect?: string | null
}

function AgentPluginIcon({ plugin }: { plugin: PluginItem }) {
  const [broken, setBroken] = useState(false)
  const localSrc = plugin.installed && plugin.icon ? appApiUrl(`/plugins/${plugin.id}/icon`) : null
  const remoteSrc = plugin.iconUrl?.trim() || null
  const src = !broken ? localSrc || remoteSrc : null

  if (src) {
    return (
      <img
        src={src}
        alt=""
        className={cn(basicCardIconClassName, "object-contain")}
        aria-hidden
        loading="lazy"
        onError={() => setBroken(true)}
      />
    )
  }
  return <TerminalIcon className={basicCardIconClassName} aria-hidden />
}

export function PluginListCard({
  busy = false,
  className,
  onInstall,
  onOpen,
  onUpdate,
  plugin,
}: {
  busy?: boolean
  className?: string
  onInstall?: (id: string) => void
  onOpen?: (plugin: PluginItem) => void
  onUpdate?: (id: string) => void
  plugin: PluginItem
}) {
  const { t } = useI18n()
  const displayName = plugin.title.trim() || plugin.name
  const updateAvailable = Boolean(plugin.updateAvailable)
  const description = plugin.description.trim()
  const detected = Boolean(plugin.detect)
  const templatePath = plugin.discoverPath?.trim() || ""
  const detectPath = plugin.detect?.path?.trim() || ""
  // Prefer the plugin's declared template so the card shows the generic path, not this machine's.
  const pathText = templatePath || detectPath
  const publisher = plugin.author.trim() || plugin.name
  const canInstall = Boolean(onInstall) && !plugin.installed
  const canUpdate = Boolean(onUpdate) && plugin.installed && updateAvailable
  const bodyText =
    plugin.kind === "agent"
      ? pathText ||
        (plugin.detect === null ? t("clientPluginNotDetected") : t("clientPluginDetectUnknown"))
      : description || t("noDescription")

  return (
    <BasicCard
      className={className}
      onClick={onOpen ? () => onOpen(plugin) : undefined}
      icon={
        plugin.kind === "agent" ? (
          <AgentPluginIcon plugin={plugin} />
        ) : plugin.kind === "service" ? (
          <PuzzleIcon className={basicCardIconClassName} aria-hidden />
        ) : undefined
      }
      title={displayName}
      subtitle={
        <>
          <BadgeCheckIcon className="size-3.5 shrink-0 text-muted-foreground" aria-hidden />
          <span className="truncate">{publisher}</span>
        </>
      }
      action={
        plugin.installed && !canUpdate ? (
          <Button
            size="icon-sm"
            variant="ghost"
            className="pointer-events-none shrink-0 text-muted-foreground hover:bg-transparent hover:text-muted-foreground"
            tabIndex={-1}
            aria-label={t("clientPluginInstalled")}
          >
            <CheckCheckIcon />
          </Button>
        ) : (
          <Button
            size="icon-sm"
            variant="ghost"
            className="shrink-0 cursor-pointer text-muted-foreground hover:bg-transparent hover:text-foreground hover:ring-[3px] hover:ring-ring/25 focus-visible:ring-[3px] focus-visible:ring-ring/30"
            disabled={busy || !(canInstall || canUpdate)}
            aria-label={canUpdate ? t("clientPluginUpdate") : t("clientPluginInstall")}
            onClick={() => {
              if (canUpdate) onUpdate?.(plugin.id)
              else onInstall?.(plugin.id)
            }}
          >
            <DownloadIcon />
          </Button>
        )
      }
      body={
        <p
          className={cn(
            "line-clamp-2 break-all",
            plugin.kind === "agent" && pathText && "font-mono",
            plugin.kind === "agent" && detected && "text-emerald-500 dark:text-emerald-400",
          )}
        >
          {bodyText}
        </p>
      }
      footer={
        <div className="flex min-w-0 items-center gap-2 font-mono text-xs tabular-nums">
          {plugin.version ? (
            <span className="truncate text-muted-foreground">{plugin.version}</span>
          ) : null}
          {plugin.kind === "agent" ? (
            <span
              className={cn(
                "shrink-0",
                plugin.detect
                  ? "text-emerald-600 dark:text-emerald-400"
                  : plugin.detect === null
                    ? "text-foreground"
                    : "text-muted-foreground",
              )}
            >
              {plugin.detect
                ? t("clientPluginDetected")
                : plugin.detect === null
                  ? t("clientPluginNotDetected")
                  : t("clientPluginDetectUnknown")}
            </span>
          ) : null}
        </div>
      }
    />
  )
}
