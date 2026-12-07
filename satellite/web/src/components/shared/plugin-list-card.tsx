import { useState } from "react"
import { PuzzleIcon, TerminalIcon } from "lucide-react"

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
  const detectPath = plugin.detect?.path?.trim() || ""
  const templatePath = plugin.discoverPath?.trim() || ""
  const pathText = detectPath || templatePath
  const publisher = plugin.author.trim() || plugin.name
  const canInstall = Boolean(onInstall) && !plugin.installed
  const canUpdate = Boolean(onUpdate) && plugin.installed && updateAvailable
  const bodyText =
    plugin.kind === "agent"
      ? pathText ||
        (plugin.detect === null
          ? t("clientPluginNotDetected")
          : t("clientPluginDetectUnknown"))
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
          <span className="truncate">{publisher}</span>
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
        <p
          className={cn(
            "line-clamp-2 break-all",
            plugin.kind === "agent" && pathText && "font-mono",
            plugin.kind === "agent" &&
              detected &&
              "text-amber-600 dark:text-amber-400",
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
                  ? "text-blue-600 dark:text-blue-400"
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
