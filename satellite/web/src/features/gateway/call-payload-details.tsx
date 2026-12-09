import { type ReactNode, useState } from "react"
import { useQuery } from "@tanstack/react-query"
import { Button } from "@/components/ui/button"
import {
  CodeBlock,
  CodeBlockBody,
  CodeBlockCopyButton,
  CodeBlockHeader,
  CodeBlockJson,
} from "@/components/ui/code-block"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { type FrameRecord, getCallFrames } from "@/lib/api/telemetry"
import { useI18n } from "@/lib/i18n-context"
import { queryKeys } from "@/lib/query-keys"

function payloadText(frame?: FrameRecord) {
  if (!frame?.payload) return null
  if (frame.truncated) return frame.payload
  try {
    const rpc = JSON.parse(frame.payload)
    const value =
      frame.kind === "request"
        ? rpc.method === "resources/read"
          ? rpc.params
          : rpc.params?.arguments
        : frame.kind === "error"
          ? rpc.error
          : rpc.result
    return JSON.stringify(value, null, 2) ?? null
  } catch {
    return frame.payload
  }
}

export function CallPayloadDetails({
  callId,
  active,
  targetName,
  targetKind,
  targetIcon,
  serviceName,
}: {
  callId: string
  active: boolean
  targetName: string
  targetKind: string
  targetIcon: ReactNode
  serviceName?: string | null
}) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const query = useQuery({
    queryKey: [...queryKeys.gatewayCallFrames(callId), active],
    queryFn: () => getCallFrames(callId),
    enabled: open,
    refetchInterval: open && active ? 1500 : false,
  })
  const request = query.data?.find((frame) => frame.kind === "request")
  const response = query.data?.find(
    (frame) => frame.direction === "down" && (!request || frame.jsonrpc_id === request.jsonrpc_id),
  )
  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogTrigger className="mt-2 flex w-full cursor-pointer items-center gap-2 border-t border-border/60 pt-2 text-left text-[11px] text-muted-foreground hover:text-foreground focus-visible:outline-ring">
        <span aria-hidden className="text-muted-foreground/70">
          ▸
        </span>
        <span>{t("gatewayCallPayload")}</span>
      </DialogTrigger>
      <DialogContent className="@container flex h-[54.4dvh] max-h-none w-[min(90vw,calc(54.4dvh*1.618))] max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none">
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[640px]:px-5">
          <DialogTitle>{t("gatewayCallPayload")}</DialogTitle>
          <DialogDescription className="sr-only">{t("gatewayCallPayload")}</DialogDescription>
        </DialogHeader>
        <div className="grid min-h-0 flex-1 grid-rows-[auto_minmax(0,1fr)] gap-4 overflow-hidden px-4 pt-4 pb-4 @min-[640px]:grid-cols-[minmax(0,30%)_minmax(0,1fr)] @min-[640px]:grid-rows-1 @min-[640px]:gap-5 @min-[640px]:px-5 @min-[640px]:pb-4">
          <aside className="flex min-w-0 items-center gap-3 @min-[640px]:mx-auto @min-[640px]:w-full @min-[640px]:flex-col @min-[640px]:justify-center @min-[640px]:gap-3 @min-[640px]:text-center">
            <span className="flex size-16 shrink-0 items-center justify-center text-muted-foreground">
              {targetIcon}
            </span>
            <div className="min-w-0 w-full">
              <p
                className="font-mono text-base font-semibold [overflow-wrap:anywhere]"
                title={targetName}
              >
                {targetName}
              </p>
              {serviceName && (
                <p className="truncate text-xs text-muted-foreground" title={serviceName}>
                  {t("service")} · {serviceName}
                </p>
              )}
            </div>
          </aside>
          <Tabs
            defaultValue="gatewayDetailArgs"
            className="flex min-h-0 min-w-0 flex-col gap-3 @min-[640px]:gap-4"
          >
            <TabsList variant="line" className="w-fit shrink-0">
              <TabsTrigger value="gatewayDetailArgs">{t("gatewayDetailArgs")}</TabsTrigger>
              <TabsTrigger value="gatewayDetailResult">{t("gatewayDetailResult")}</TabsTrigger>
            </TabsList>
            {(
              [
                ["gatewayDetailArgs", request],
                ["gatewayDetailResult", response],
              ] as const
            ).map(([key, frame]) => {
              const text = open ? payloadText(frame) : null
              return (
                <TabsContent
                  key={key}
                  value={key}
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
                      <span className="truncate">
                        JSON
                        {frame?.truncated && ` · ${t("gatewayTruncated")}`}
                      </span>
                      {text != null && (
                        <CodeBlockCopyButton
                          value={text}
                          className="text-[#d4d4d4] hover:bg-[#6e7281] hover:text-white"
                        />
                      )}
                    </CodeBlockHeader>
                    <CodeBlockBody
                      variant="response"
                      fill
                      bare
                      className="bg-transparent p-0 text-white"
                    >
                      <div className="min-h-0 flex-1 overflow-auto px-2.5 pb-2.5 font-mono text-sm leading-relaxed whitespace-pre-wrap [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden">
                        {query.isPending ? (
                          t("loading")
                        ) : query.isError ? (
                          t("gatewayPayloadLoadFailed")
                        ) : text == null ? (
                          t("gatewayPayloadMissing")
                        ) : (
                          <CodeBlockJson text={text} theme="dark" />
                        )}
                      </div>
                    </CodeBlockBody>
                  </CodeBlock>
                </TabsContent>
              )
            })}
          </Tabs>
        </div>
        <div className="flex shrink-0 items-center justify-end border-t px-4 py-3.5 @min-[640px]:px-5">
          <Button type="button" size="sm" onClick={() => setOpen(false)}>
            {t("confirm")}
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  )
}
