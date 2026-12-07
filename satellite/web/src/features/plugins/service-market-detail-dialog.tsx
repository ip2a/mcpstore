import { useMemo, useState, type ReactNode } from "react"

import { DefaultServiceIcon } from "@/components/shared/default-service-icon"
import { Button } from "@/components/ui/button"
import {
  CodeBlock,
  CodeBlockActions,
  CodeBlockBody,
  CodeBlockCopyButton,
  CodeBlockHeader,
} from "@/components/ui/code-block"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Spinner } from "@/components/ui/spinner"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { fillMarketServiceConfig, type MarketServiceItem } from "@/lib/api/plugins"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

type AsideTab = "preview" | "info"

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

function marketPreviewJson(item: MarketServiceItem) {
  const config = fillMarketServiceConfig(item, {})
  return JSON.stringify({ mcpServers: { [item.name]: config } }, null, 2)
}

export function ServiceMarketDetailDialog({
  busy = false,
  installed = false,
  item,
  onClose,
  onInstall,
}: {
  busy?: boolean
  installed?: boolean
  item: MarketServiceItem
  onClose: () => void
  onInstall: (item: MarketServiceItem, values: Record<string, string>) => Promise<void>
}) {
  const { t } = useI18n()
  const [tab, setTab] = useState<AsideTab>("preview")
  const [submitting, setSubmitting] = useState(false)
  const [iconBroken, setIconBroken] = useState(false)

  const previewText = useMemo(() => marketPreviewJson(item), [item])
  const icon = item.icon?.trim() && !iconBroken ? item.icon.trim() : null
  const statusLabel = installed
    ? t("clientPluginInstalled")
    : item.publisher?.trim() || item.id
  const sameId = item.id === item.name
  const configText = useMemo(() => JSON.stringify(item.config, null, 2), [item.config])

  async function submit() {
    if (installed || busy || submitting) return
    setSubmitting(true)
    try {
      await onInstall(item, {})
    } finally {
      setSubmitting(false)
    }
  }

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open && !busy && !submitting) onClose()
      }}
    >
      <DialogContent
        className={cn(
          "@container flex max-h-none max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none",
          "h-[54.4dvh] w-[min(90vw,calc(54.4dvh*1.618))]",
        )}
      >
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[640px]:px-5">
          <DialogTitle className="truncate font-mono">{item.title}</DialogTitle>
          <DialogDescription className="sr-only">
            {t("detail")} {item.title}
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
                  {icon ? (
                    <img
                      src={icon}
                      alt=""
                      className="size-16 object-contain"
                      onError={() => setIconBroken(true)}
                    />
                  ) : (
                    <DefaultServiceIcon className="size-16" />
                  )}
                </span>
                <div className="min-w-0 w-full">
                  <p className="truncate px-7 font-mono text-base font-semibold">{item.title}</p>
                  <p
                    className={cn(
                      "mt-1 text-xs",
                      installed
                        ? "text-emerald-600 dark:text-emerald-500"
                        : "text-muted-foreground",
                    )}
                  >
                    {statusLabel}
                  </p>
                </div>
              </div>
            </QuietScroll>

            <aside className="flex h-full min-h-0 min-w-0 w-full flex-col max-h-[min(40dvh,20rem)] overflow-hidden pt-2 @min-[640px]:h-full @min-[640px]:max-h-none">
              <Tabs
                value={tab}
                onValueChange={(value) => setTab(value as AsideTab)}
                className="flex min-h-0 flex-1 flex-col gap-3 @min-[640px]:gap-4"
              >
                <TabsList
                  variant="line"
                  className="h-9 w-fit max-w-full shrink-0 justify-start overflow-x-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden"
                >
                  <TabsTrigger value="preview" className="flex-none">
                    Preview
                  </TabsTrigger>
                  <TabsTrigger value="info" className="flex-none">
                    {t("detail")}
                  </TabsTrigger>
                </TabsList>

                <TabsContent
                  value="preview"
                  className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  <CodeBlock
                    variant="response"
                    className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-lg border-0 bg-[#1d1e22] p-0.5 text-white shadow-[0_4px_30px_rgba(0,0,0,0.5)]"
                  >
                    <CodeBlockHeader
                      variant="response"
                      className="shrink-0 border-0 bg-transparent px-2.5 py-2.5 text-[#d4d4d4]"
                    >
                      <span className="text-xs uppercase tracking-wide text-[#d4d4d4]/50">
                        JSON
                      </span>
                      <CodeBlockActions>
                        <CodeBlockCopyButton
                          value={previewText}
                          className="text-[#d4d4d4] hover:bg-[#6e7281] hover:text-white"
                        />
                      </CodeBlockActions>
                    </CodeBlockHeader>
                    <CodeBlockBody
                      variant="response"
                      fill
                      bare
                      className="bg-transparent p-0 text-white"
                    >
                      <div className="min-h-0 flex-1 overflow-auto px-2.5 pb-2.5 font-mono text-sm leading-relaxed text-[#b6cea8] whitespace-pre-wrap [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
                        {previewText}
                      </div>
                    </CodeBlockBody>
                  </CodeBlock>
                </TabsContent>

                <TabsContent
                  value="info"
                  className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
                >
                  <QuietScroll className="h-full">
                    <div className="flex flex-col gap-4 pr-1 pb-1">
                      <Section title="Overview">
                        <Row label="ID" value={item.id} />
                        {!sameId ? <Row label="Name" value={item.name} /> : null}
                        <Row label="Title" value={item.title || null} />
                        <Row label="Publisher" value={item.publisher || null} mono={false} />
                        <Row
                          label="Description"
                          value={item.description || null}
                          mono={false}
                          last
                        />
                      </Section>

                      <Section title="Connection">
                        <Row label="Transport" value={item.transport || null} />
                        <Row label="Homepage" value={item.homepage || null} />
                        <Row
                          label="Sign-in"
                          value={
                            item.sign_in == null ? null : item.sign_in ? (
                              <StatusPill tone="info">{t("serviceMarketSignIn")}</StatusPill>
                            ) : (
                              <StatusPill tone="muted">no</StatusPill>
                            )
                          }
                          mono={false}
                        />
                        <Row
                          label="Matched"
                          value={
                            item.matched == null ? null : item.matched ? (
                              <StatusPill tone="ok">{t("serviceMarketAddressMatch")}</StatusPill>
                            ) : (
                              <StatusPill tone="muted">no</StatusPill>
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
                            installed ? (
                              <StatusPill tone="ok">{t("clientPluginInstalled")}</StatusPill>
                            ) : (
                              <StatusPill tone="muted">not installed</StatusPill>
                            )
                          }
                          mono={false}
                        />
                        <Row
                          label="Inputs"
                          value={item.inputs.length ? String(item.inputs.length) : "0"}
                          last
                        />
                      </Section>

                      <Section title="Config">
                        <Row label="Payload" value={configText} last />
                      </Section>

                      <Section title="Assets">
                        <Row label="Icon" value={item.icon || null} last />
                      </Section>
                    </div>
                  </QuietScroll>
                </TabsContent>
              </Tabs>
            </aside>
          </div>

          <div className="shrink-0 border-t px-5 py-3.5">
            <DialogFooter className="sm:justify-end">
              <div className="flex flex-col-reverse gap-2 sm:flex-row">
                <Button
                  type="button"
                  variant="outline"
                  disabled={busy || submitting}
                  onClick={onClose}
                >
                  {t("cancel")}
                </Button>
                <Button
                  type="button"
                  disabled={installed || busy || submitting}
                  onClick={() => void submit()}
                >
                  {submitting ? <Spinner className="size-4" /> : null}
                  {installed ? t("clientPluginInstalled") : t("clientPluginInstall")}
                </Button>
              </div>
            </DialogFooter>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}
