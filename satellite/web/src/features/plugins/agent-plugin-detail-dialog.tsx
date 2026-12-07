import { useState, type ReactNode } from "react"
import { TerminalIcon } from "lucide-react"

import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Field, FieldLabel } from "@/components/ui/field"
import type { PluginItem } from "@/components/shared/plugin-list-card"
import { appApiUrl } from "@/lib/api/client"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

function QuietScroll({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <div
      className={cn(
        "min-h-0 overflow-x-hidden overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden",
        className,
      )}
    >
      {children}
    </div>
  )
}

function DetailRow({ label, value }: { label: string; value: ReactNode }) {
  const empty = value == null || value === ""
  return (
    <Field>
      <FieldLabel className="font-mono text-[11px] uppercase tracking-wide text-muted-foreground">
        {label}
      </FieldLabel>
      <div className="min-w-0 break-words font-mono text-sm text-foreground">
        {empty ? <span className="text-muted-foreground">—</span> : value}
      </div>
    </Field>
  )
}

function AgentDetailIcon({ plugin }: { plugin: PluginItem }) {
  const [broken, setBroken] = useState(false)
  const localSrc = plugin.installed && plugin.icon ? appApiUrl(`/plugins/${plugin.id}/icon`) : null
  const remoteSrc = plugin.iconUrl?.trim() || null
  const src = !broken ? localSrc || remoteSrc : null

  if (src) {
    return (
      <img
        src={src}
        alt=""
        className="size-16 object-contain"
        aria-hidden
        onError={() => setBroken(true)}
      />
    )
  }
  return <TerminalIcon className="size-16" aria-hidden />
}

function formatDetectStatus(
  detect: PluginItem["detect"],
  t: (key: "clientPluginDetected" | "clientPluginNotDetected" | "clientPluginDetectUnknown") => string,
) {
  if (detect) return t("clientPluginDetected")
  if (detect === null) return t("clientPluginNotDetected")
  return t("clientPluginDetectUnknown")
}

export function AgentPluginDetailDialog({
  busy = false,
  onClose,
  onInstall,
  onUpdate,
  plugin,
}: {
  busy?: boolean
  onClose: () => void
  onInstall?: (id: string) => void
  onUpdate?: (id: string) => void
  plugin: PluginItem
}) {
  const { t } = useI18n()
  const displayName = plugin.title.trim() || plugin.name
  const canInstall = Boolean(onInstall) && !plugin.installed
  const canUpdate = Boolean(onUpdate) && plugin.installed && Boolean(plugin.updateAvailable)
  const statusLabel = plugin.installed
    ? plugin.updateAvailable
      ? t("clientPluginUpdateAvailable", { version: plugin.marketVersion || plugin.version })
      : t("clientPluginInstalled")
    : plugin.author.trim() || plugin.name

  const confirmLabel = canInstall
    ? t("clientPluginInstall")
    : canUpdate
      ? t("clientPluginUpdate")
      : t("confirm")

  function onConfirm() {
    if (canInstall) {
      onInstall?.(plugin.id)
      return
    }
    if (canUpdate) {
      onUpdate?.(plugin.id)
      return
    }
    onClose()
  }

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open && !busy) onClose()
      }}
    >
      <DialogContent
        className={cn(
          "@container flex max-h-none max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none",
          "h-[54.4dvh] w-[min(90vw,calc(54.4dvh*1.618))]",
        )}
      >
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[640px]:px-5">
          <DialogTitle className="truncate font-mono">{displayName}</DialogTitle>
          <DialogDescription className="sr-only">
            {t("detail")} {displayName}
          </DialogDescription>
        </DialogHeader>

        <div className="flex min-h-0 flex-1 flex-col">
          <div className="grid min-h-0 flex-1 grid-cols-1 grid-rows-[minmax(0,1fr)_auto] gap-4 overflow-hidden px-4 pb-4 pt-0 @min-[640px]:grid-cols-[auto_minmax(0,1fr)] @min-[640px]:grid-rows-1 @min-[640px]:gap-5 @min-[640px]:px-5 @min-[640px]:pb-4">
            <QuietScroll className="flex min-h-0 pt-4 @min-[640px]:h-full @min-[640px]:w-auto @min-[640px]:max-w-full @min-[640px]:aspect-[1/1.618]">
              <div className="m-auto flex w-full min-w-0 flex-col items-center gap-3 rounded-lg text-center">
                <span
                  aria-hidden
                  className="flex size-16 shrink-0 items-center justify-center text-muted-foreground"
                >
                  <AgentDetailIcon plugin={plugin} />
                </span>
                <div className="min-w-0 w-full">
                  <p className="truncate px-7 font-mono text-base font-semibold">{displayName}</p>
                  <p
                    className={cn(
                      "mt-1 text-xs",
                      plugin.installed
                        ? "text-emerald-600 dark:text-emerald-500"
                        : "text-muted-foreground",
                    )}
                  >
                    {statusLabel}
                  </p>
                  <p className="mt-1 text-xs text-muted-foreground">
                    {formatDetectStatus(plugin.detect, t)}
                  </p>
                </div>
              </div>
            </QuietScroll>

            <aside className="flex h-full min-h-0 min-w-0 w-full flex-col max-h-[min(40dvh,20rem)] overflow-hidden pt-2 @min-[640px]:h-full @min-[640px]:max-h-none">
              <QuietScroll className="h-full">
                <div className="flex flex-col gap-4 pr-1">
                  <DetailRow label="id" value={plugin.id} />
                  <DetailRow label="name" value={plugin.name} />
                  <DetailRow label="label" value={plugin.title} />
                  <DetailRow label="description" value={plugin.description || null} />
                  <DetailRow label="author" value={plugin.author} />
                  <DetailRow label="kind" value={plugin.kind} />
                  <DetailRow label="version" value={plugin.version || null} />
                  <DetailRow label="market_version" value={plugin.marketVersion || null} />
                  <DetailRow label="installed_version" value={plugin.installedVersion || null} />
                  <DetailRow label="installed" value={String(plugin.installed)} />
                  <DetailRow
                    label="update_available"
                    value={plugin.updateAvailable == null ? null : String(plugin.updateAvailable)}
                  />
                  <DetailRow
                    label="enabled"
                    value={plugin.enabled == null ? null : String(plugin.enabled)}
                  />
                  <DetailRow
                    label="spec_version"
                    value={plugin.specVersion == null ? null : String(plugin.specVersion)}
                  />
                  <DetailRow label="error" value={plugin.error || null} />
                  <DetailRow label="icon" value={plugin.icon || null} />
                  <DetailRow label="icon_url" value={plugin.iconUrl || null} />
                  <DetailRow
                    label="detect"
                    value={
                      plugin.detect === undefined
                        ? null
                        : plugin.detect === null
                          ? "null"
                          : formatDetectStatus(plugin.detect, t)
                    }
                  />
                  <DetailRow label="detect.id" value={plugin.detect?.id || null} />
                  <DetailRow label="detect.label" value={plugin.detect?.label || null} />
                  <DetailRow label="detect.path" value={plugin.detect?.path || null} />
                  <DetailRow label="detect.by" value={plugin.detect?.by || null} />
                  <DetailRow label="discover_path" value={plugin.discoverPath || null} />
                  <DetailRow label="catalog_fetched_at" value={plugin.catalogFetchedAt || null} />
                  <DetailRow label="last_detect" value={plugin.lastDetect || null} />
                </div>
              </QuietScroll>
            </aside>
          </div>

          <div className="shrink-0 border-t px-5 py-3.5">
            <DialogFooter className="sm:justify-end">
              <div className="flex flex-col-reverse gap-2 sm:flex-row">
                <Button type="button" variant="outline" disabled={busy} onClick={onClose}>
                  {t("cancel")}
                </Button>
                <Button type="button" disabled={busy} onClick={onConfirm}>
                  {confirmLabel}
                </Button>
              </div>
            </DialogFooter>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}
