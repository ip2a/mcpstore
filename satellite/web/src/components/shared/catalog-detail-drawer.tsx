import type { ReactNode } from "react"
import { Maximize2Icon, Minimize2Icon } from "lucide-react"

import { Button } from "@/components/ui/button"
import { Sheet, SheetContent, SheetTitle } from "@/components/ui/sheet"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

/**
 * Catalog detail panel built on the official Sheet (slide-in-from-right).
 * Non-modal, no overlay — cards stay interactive; expand fills the viewport width.
 */
export function CatalogDetailDrawer({
  open,
  expanded,
  onExpandedChange,
  onClose,
  children,
  className,
  title,
}: {
  open: boolean
  expanded: boolean
  onExpandedChange: (expanded: boolean) => void
  onClose: () => void
  children: ReactNode
  className?: string
  /** Accessible title for the sheet (visually hidden). */
  title?: string
}) {
  const { t } = useI18n()

  return (
    <Sheet
      open={open}
      modal={false}
      onOpenChange={(next) => {
        if (!next) onClose()
      }}
    >
      <SheetContent
        side="right"
        showOverlay={false}
        onInteractOutside={(event) => event.preventDefault()}
        onPointerDownOutside={(event) => event.preventDefault()}
        className={cn(
          "gap-0 p-0 transition-[max-width] duration-300 ease-in-out",
          expanded && "max-w-none sm:max-w-none",
          className,
        )}
      >
        <SheetTitle className="sr-only">{title || t("details")}</SheetTitle>
        <div className="absolute top-4 right-12 z-10">
          <Button
            type="button"
            size="icon-sm"
            variant="ghost"
            className="rounded-xs opacity-70 hover:opacity-100"
            aria-label={expanded ? t("collapse") : t("expand")}
            title={expanded ? t("collapse") : t("expand")}
            onClick={() => onExpandedChange(!expanded)}
          >
            {expanded ? <Minimize2Icon /> : <Maximize2Icon />}
          </Button>
        </div>
        <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden pt-12">
          {children}
        </div>
      </SheetContent>
    </Sheet>
  )
}
