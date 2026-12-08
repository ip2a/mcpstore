import { useState } from "react"
import { useQuery } from "@tanstack/react-query"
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

export function CallPayloadDetails({ callId, active }: { callId: string; active: boolean }) {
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
    <details
      className="group mt-2 border-t border-border/60 pt-2"
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary className="flex cursor-pointer list-none items-center gap-2 text-[11px] text-muted-foreground marker:content-none [&::-webkit-details-marker]:hidden">
        <span aria-hidden className="transition-transform group-open:rotate-90">
          ▸
        </span>
        {t("gatewayCallPayload")}
      </summary>
      {open &&
        (query.isPending ? (
          <p>{t("loading")}</p>
        ) : query.isError ? (
          <p>{t("gatewayPayloadLoadFailed")}</p>
        ) : (
          <dl className="mt-2 space-y-2">
            {(
              [
                ["gatewayDetailArgs", request],
                ["gatewayDetailResult", response],
              ] as const
            ).map(([key, frame]) => (
              <div key={key}>
                <dt className="text-xs font-semibold">
                  {t(key)}
                  {frame?.truncated && ` · ${t("gatewayTruncated")}`}
                </dt>
                <dd>
                  <pre className="mt-1 max-h-64 overflow-auto whitespace-pre-wrap break-all rounded bg-muted p-2">
                    {payloadText(frame) ?? t("gatewayPayloadMissing")}
                  </pre>
                </dd>
              </div>
            ))}
          </dl>
        ))}
    </details>
  )
}
