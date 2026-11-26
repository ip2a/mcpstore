import { useState } from "react"
import { PuzzleIcon, TerminalIcon } from "lucide-react"

import { BasicCard, basicCardIconClassName } from "@/components/shared/basic-card"
import { Button } from "@/components/ui/button"
import { appApiUrl } from "@/lib/api/client"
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
  /** Icon file name when the upstream ships one; served from disk once installed. */
  icon?: string | null
  /** Absolute market icon URL when the catalog ships one; usable before install. */
  iconUrl?: string | null
}

function AgentPluginIcon({ plugin }: { plugin: PluginItem }) {
  const [broken, setBroken] = useState(false)
  const localSrc =
    plugin.installed && plugin.icon ? appApiUrl(`/plugins/${plugin.id}/icon`) : null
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
      body={<p className="line-clamp-2">{description || t("noDescription")}</p>}
      footer={
        plugin.version ? (
          <p className="truncate font-mono tabular-nums">{plugin.version}</p>
        ) : undefined
      }
    />
  )
}
