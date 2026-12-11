import { RefreshCwIcon, Trash2Icon } from "lucide-react"

import { ServiceStatusBadge } from "@/components/shared/service-status-badge"
import { DIALOG_COMPACT_SIZE } from "@/components/shared/dialog-size"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import {
  isServiceRunning,
  ServiceConnectionButton,
} from "@/features/services/service-connection-button"
import { useI18n } from "@/lib/i18n-context"
import type { ServiceInstance, ServiceState } from "@/lib/api"

export function ServiceStatusActionsDialog({
  busy,
  open,
  service,
  serviceState,
  onConnect,
  onDelete,
  onDisconnect,
  onOpenChange,
  onRestart,
}: {
  busy: string | null
  open: boolean
  service: ServiceInstance
  serviceState?: ServiceState
  onConnect: () => void
  onDelete: () => void
  onDisconnect: () => void
  onOpenChange: (open: boolean) => void
  onRestart: () => void
}) {
  const { t } = useI18n()
  const currentState = serviceState || service.state
  const running = isServiceRunning(currentState)

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className={DIALOG_COMPACT_SIZE}>
        <DialogHeader>
          <DialogTitle>{t("serviceState")}</DialogTitle>
        </DialogHeader>
        <div className="flex items-center gap-2">
          <span className="text-sm text-muted-foreground">{t("current")}</span>
          <ServiceStatusBadge state={currentState} config={service.effective_config} />
        </div>
        <div className="flex flex-col gap-2">
          <ServiceConnectionButton
            busy={busy}
            className="w-full"
            instanceId={service.instance_id}
            state={currentState}
            onConnect={onConnect}
            onDisconnect={onDisconnect}
            size="default"
            variant={running ? "outline" : "default"}
          />
          <Button variant="outline" onClick={onRestart} disabled={Boolean(busy)}>
            <RefreshCwIcon data-icon="inline-start" />
            {t("restart")}
          </Button>
          <Button
            variant="destructive"
            onClick={() => {
              onOpenChange(false)
              onDelete()
            }}
            disabled={Boolean(busy)}
          >
            <Trash2Icon data-icon="inline-start" />
            {t("delete")}
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  )
}
