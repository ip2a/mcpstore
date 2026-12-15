import { useState, type ComponentProps } from "react"

import { AgentAddServiceForm } from "@/features/services/agent-add-service-form"
import { DIALOG_FORM_SIZE } from "@/components/shared/dialog-size"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { useI18n } from "@/lib/i18n-context"

/**
 * Add-service dialog pinned to one agent scope. Opened from the scope page's
 * "Add" row; the agent never changes inside the dialog.
 */
export function AgentAddServiceDialog(props: {
  agentId: string
  onAdded: (connectedInstanceId?: string) => Promise<void>
  onOpenChange?: (open: boolean) => void
  open?: boolean
  size?: ComponentProps<"div">["className"]
}) {
  const { t } = useI18n()
  const [internalOpen, setInternalOpen] = useState(false)
  const [session, setSession] = useState(0)
  const open = props.open ?? internalOpen

  function onOpenChange(next: boolean) {
    if (props.open === undefined) {
      setInternalOpen(next)
    }
    props.onOpenChange?.(next)
    if (next) setSession((value) => value + 1)
  }

  async function handleAdded(connectedInstanceId?: string) {
    onOpenChange(false)
    await props.onAdded(connectedInstanceId)
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className={props.size ?? DIALOG_FORM_SIZE}>
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[560px]:px-5">
          <DialogTitle>{t("agentAddServiceTitle", { agent: props.agentId })}</DialogTitle>
          <DialogDescription>
            {t("agentAddServiceDescription", { agent: props.agentId })}
          </DialogDescription>
        </DialogHeader>
        <AgentAddServiceForm
          key={session}
          agentId={props.agentId}
          onAdded={handleAdded}
          onCancel={() => onOpenChange(false)}
        />
      </DialogContent>
    </Dialog>
  )
}
