import {
  useLayoutEffect,
  useState,
  type CSSProperties,
  type ReactNode,
  type RefObject,
} from "react"
import { SquareArrowUpRightEnterIcon, XIcon } from "lucide-react"

import { computeTwoCardSpanPx } from "@/components/shared/fluid-card-grid"
import { Button } from "@/components/ui/button"
import { Sheet, SheetContent, SheetTitle } from "@/components/ui/sheet"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

type AnchorFrame = {
  top: number
  left: number
  right: number
  width: number
  height: number
  /** Live FluidCardGrid width when present — used for two-card drawer span. */
  gridWidth: number
}

function readAnchorFrame(node: HTMLElement): AnchorFrame {
  const rect = node.getBoundingClientRect()
  const grid = node.querySelector<HTMLElement>("[data-fluid-card-grid]")
  const gridWidth = grid?.getBoundingClientRect().width || rect.width
  return {
    top: rect.top,
    left: rect.left,
    right: window.innerWidth - rect.right,
    width: rect.width,
    height: rect.height,
    gridWidth,
  }
}

/**
 * Catalog detail panel built on the official Sheet (slide-in-from-right).
 * Transparent overlay keeps the backdrop undimmed while outside clicks dismiss.
 * Vertical bounds follow `anchorRef` instead of the full viewport.
 * Expand opens the full primitive detail page (preview → detail).
 */
export function CatalogDetailDrawer({
  open,
  onOpenDetail,
  onClose,
  children,
  className,
  title,
  anchorRef,
}: {
  open: boolean
  /** Jump to the full tool / resource / prompt detail page. */
  onOpenDetail?: () => void
  onClose: () => void
  children: ReactNode
  className?: string
  /** Accessible title for the sheet (visually hidden). */
  title?: string
  /** Content pane whose top/bottom the drawer should match. */
  anchorRef: RefObject<HTMLElement | null>
}) {
  const { t } = useI18n()
  const [frame, setFrame] = useState<AnchorFrame | null>(null)

  useLayoutEffect(() => {
    const node = anchorRef.current
    if (!node) return

    const update = () => setFrame(readAnchorFrame(node))
    update()

    const observer = new ResizeObserver(update)
    observer.observe(node)
    window.addEventListener("resize", update)
    window.addEventListener("scroll", update, true)
    return () => {
      observer.disconnect()
      window.removeEventListener("resize", update)
      window.removeEventListener("scroll", update, true)
    }
  }, [anchorRef, open])

  const positioned = Boolean(frame && frame.height > 0)
  // Same math as FluidCardGrid: track×2 + gap-4.
  const drawerWidth = frame ? computeTwoCardSpanPx(frame.gridWidth) : 0
  const contentStyle: CSSProperties | undefined = frame
    ? {
        top: frame.top,
        height: frame.height,
        right: frame.right,
        bottom: "auto",
        maxWidth: "none",
        width: drawerWidth,
      }
    : undefined

  return (
    <Sheet
      open={open}
      onOpenChange={(next) => {
        if (!next) onClose()
      }}
    >
      <SheetContent
        side="right"
        showCloseButton={false}
        // Transparent overlay: no dim, but captures outside clicks to dismiss.
        overlayClassName="bg-transparent"
        style={contentStyle}
        className={cn(
          "inset-y-auto z-[51] gap-0 overflow-hidden rounded-lg border border-border/50 p-0 shadow-xl",
          "transition-[width,left,right] duration-300 ease-in-out",
          !positioned && "invisible",
          className,
        )}
      >
        <SheetTitle className="sr-only">{title || t("details")}</SheetTitle>
        <div className="flex h-12 shrink-0 items-center justify-end gap-0.5 border-b border-border/60 bg-background px-3">
          {onOpenDetail ? (
            <Button
              type="button"
              size="icon-sm"
              variant="ghost"
              aria-label={t("expand")}
              title={t("expand")}
              onClick={onOpenDetail}
            >
              <SquareArrowUpRightEnterIcon />
            </Button>
          ) : null}
          <Button
            type="button"
            size="icon-sm"
            variant="ghost"
            aria-label={t("close")}
            title={t("close")}
            onClick={onClose}
          >
            <XIcon />
          </Button>
        </div>
        <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">{children}</div>
      </SheetContent>
    </Sheet>
  )
}
