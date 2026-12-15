import { useState } from "react"
import { PencilIcon, SettingsIcon } from "lucide-react"

import { Button } from "@/components/ui/button"
import { DIALOG_CONTENT_SIZE } from "@/components/shared/dialog-size"
import { Dialog, DialogContent, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { RouteEditor } from "@/features/routes/route-editor"
import type { ServiceInstance, ScopeView } from "@/lib/api"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

export function ToolConfigRow({
  service,
  tool,
  scope,
  readOnly = false,
  hasOverride = false,
}: {
  service: ServiceInstance
  tool: { name: string; description: string; title?: string | null }
  scope: ScopeView
  readOnly?: boolean
  hasOverride?: boolean
}) {
  const { t } = useI18n()
  const [editing, setEditing] = useState(false)
  const displayName = tool.title?.trim() || tool.name

  const scopeRef =
    scope.type === "all" || scope.type === "store"
      ? { type: "store" as const }
      : { type: "agent" as const, agent_id: scope.agent_id }

  return (
    <>
      <div
        className={cn(
          "flex items-center gap-3 border-b border-border/50 px-4 py-2 last:border-0 hover:bg-muted/30",
          hasOverride && "bg-accent/20",
        )}
      >
        <span className="min-w-0 flex-1">
          <span className="flex items-center gap-2">
            <span className="block font-mono text-sm font-medium">{displayName}</span>
            {hasOverride ? (
              <SettingsIcon className="size-3 shrink-0 text-accent-foreground/60" />
            ) : null}
          </span>
          {tool.description ? (
            <span className="mt-0.5 block text-xs text-muted-foreground line-clamp-1">
              {tool.description}
            </span>
          ) : null}
        </span>

        {!readOnly ? (
          <Button
            size="sm"
            variant="ghost"
            className="shrink-0"
            onClick={() => setEditing(true)}
            title={t("edit")}
          >
            <PencilIcon className="size-3.5" />
          </Button>
        ) : null}
      </div>

      {!readOnly ? (
        <Dialog open={editing} onOpenChange={setEditing}>
          <DialogContent
            className={cn(
              DIALOG_CONTENT_SIZE,
              "overflow-y-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden",
            )}
          >
            <DialogHeader className="shrink-0 border-b px-6 py-4">
              <DialogTitle>
                {t("editTool")}: {displayName}
              </DialogTitle>
            </DialogHeader>
            <div className="min-h-0 flex-1 overflow-y-auto px-6 py-4 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden">
              <RouteEditor
                kind="tool"
                serviceName={service.service_name}
                componentKey={tool.name}
                scope={scopeRef}
                onSuccess={() => setEditing(false)}
              />
            </div>
          </DialogContent>
        </Dialog>
      ) : null}
    </>
  )
}
