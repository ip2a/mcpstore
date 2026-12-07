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
import { Field, FieldLabel } from "@/components/ui/field"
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
                    <div className="flex flex-col gap-4 pr-1">
                      <DetailRow label="id" value={item.id} />
                      <DetailRow label="name" value={item.name} />
                      <DetailRow label="title" value={item.title} />
                      <DetailRow label="publisher" value={item.publisher || null} />
                      <DetailRow label="description" value={item.description || null} />
                      <DetailRow label="transport" value={item.transport} />
                      <DetailRow label="homepage" value={item.homepage || null} />
                      <DetailRow label="icon" value={item.icon || null} />
                      <DetailRow
                        label="sign_in"
                        value={item.sign_in == null ? null : String(item.sign_in)}
                      />
                      <DetailRow
                        label="matched"
                        value={item.matched == null ? null : String(item.matched)}
                      />
                      <DetailRow
                        label="inputs"
                        value={item.inputs.length ? String(item.inputs.length) : "0"}
                      />
                      <DetailRow label="config" value={JSON.stringify(item.config, null, 2)} />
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
