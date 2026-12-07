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

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="flex flex-col gap-2.5">
      <h3 className="text-[11px] font-medium tracking-wide text-muted-foreground uppercase">
        {title}
      </h3>
      <div className="overflow-hidden rounded-lg border border-border/60 bg-muted/20">
        {children}
      </div>
    </section>
  )
}

function Row({
  label,
  value,
  mono = true,
  last = false,
}: {
  label: string
  value: ReactNode
  mono?: boolean
  last?: boolean
}) {
  const empty = value == null || value === ""
  return (
    <div
      className={cn(
        "grid grid-cols-[7.5rem_minmax(0,1fr)] items-start gap-3 px-3 py-2.5 text-sm",
        !last && "border-b border-border/50",
      )}
    >
      <span className="pt-0.5 text-xs text-muted-foreground">{label}</span>
      <div className={cn("min-w-0 break-words text-foreground", mono && "font-mono text-[13px]")}>
        {empty ? <span className="text-muted-foreground">—</span> : value}
      </div>
    </div>
  )
}

function StatusPill({
  tone,
  children,
}: {
  tone: "ok" | "warn" | "muted" | "info"
  children: ReactNode
}) {
  return (
    <span
      className={cn(
        "inline-flex items-center rounded-md px-1.5 py-0.5 text-xs font-medium",
        tone === "ok" && "bg-emerald-500/15 text-emerald-700 dark:text-emerald-400",
        tone === "warn" && "bg-amber-500/15 text-amber-700 dark:text-amber-400",
        tone === "info" && "bg-sky-500/15 text-sky-700 dark:text-sky-400",
        tone === "muted" && "bg-muted text-muted-foreground",
      )}
    >
      {children}
    </span>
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

  const detected = Boolean(plugin.detect)
  const pathShown = plugin.detect?.path?.trim() || plugin.discoverPath?.trim() || null
  const sameId = plugin.id === plugin.name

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
                <div className="flex flex-col gap-4 pr-1 pb-1">
                  <Section title="Overview">
                    <Row label="ID" value={plugin.id} />
                    {!sameId ? <Row label="Name" value={plugin.name} /> : null}
                    <Row label="Label" value={plugin.title || null} />
                    <Row label="Author" value={plugin.author || null} mono={false} />
                    <Row
                      label="Description"
                      value={plugin.description || null}
                      mono={false}
                      last
                    />
                  </Section>

                  <Section title="Version">
                    <Row label="Market" value={plugin.marketVersion || plugin.version || null} />
                    <Row label="Installed" value={plugin.installedVersion || null} />
                    <Row
                      label="Update"
                      value={
                        plugin.updateAvailable ? (
                          <StatusPill tone="warn">
                            {t("clientPluginUpdateAvailable", {
                              version: plugin.marketVersion || plugin.version,
                            })}
                          </StatusPill>
                        ) : (
                          <StatusPill tone="muted">up to date</StatusPill>
                        )
                      }
                      mono={false}
                      last
                    />
                  </Section>

                  <Section title="Install">
                    <Row
                      label="Status"
                      value={
                        plugin.installed ? (
                          <StatusPill tone="ok">{t("clientPluginInstalled")}</StatusPill>
                        ) : (
                          <StatusPill tone="muted">not installed</StatusPill>
                        )
                      }
                      mono={false}
                    />
                    <Row
                      label="Enabled"
                      value={
                        plugin.enabled == null ? null : plugin.enabled ? (
                          <StatusPill tone="ok">enabled</StatusPill>
                        ) : (
                          <StatusPill tone="muted">disabled</StatusPill>
                        )
                      }
                      mono={false}
                    />
                    <Row
                      label="Spec"
                      value={plugin.specVersion == null ? null : String(plugin.specVersion)}
                    />
                    <Row label="Error" value={plugin.error || null} mono={false} last />
                  </Section>

                  <Section title="Discovery">
                    <Row
                      label="Status"
                      value={
                        detected ? (
                          <StatusPill tone="info">{t("clientPluginDetected")}</StatusPill>
                        ) : plugin.detect === null ? (
                          <StatusPill tone="muted">{t("clientPluginNotDetected")}</StatusPill>
                        ) : (
                          <StatusPill tone="muted">{t("clientPluginDetectUnknown")}</StatusPill>
                        )
                      }
                      mono={false}
                    />
                    <Row
                      label="Path"
                      value={
                        pathShown ? (
                          <span
                            className={cn(
                              detected && "text-amber-600 dark:text-amber-400",
                            )}
                          >
                            {pathShown}
                          </span>
                        ) : null
                      }
                    />
                    <Row label="Template" value={plugin.discoverPath || null} />
                    <Row label="By" value={plugin.detect?.by || null} last={!plugin.detect} />
                    {plugin.detect ? (
                      <>
                        <Row label="Hit ID" value={plugin.detect.id || null} />
                        <Row label="Hit label" value={plugin.detect.label || null} last />
                      </>
                    ) : null}
                  </Section>

                  <Section title="Catalog">
                    <Row label="Fetched" value={plugin.catalogFetchedAt || null} />
                    <Row label="Last detect" value={plugin.lastDetect || null} />
                    <Row label="Icon" value={plugin.icon || null} />
                    <Row label="Icon URL" value={plugin.iconUrl || null} last />
                  </Section>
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
