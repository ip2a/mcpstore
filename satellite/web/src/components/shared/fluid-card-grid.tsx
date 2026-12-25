import { useEffect, useRef, useState, type CSSProperties, type ReactNode } from "react"

import { cn } from "@/lib/utils"

/** Ideal card track width (matches BasicCard design + default window math). */
export const FLUID_CARD_MAX_REM = 16
/** Narrowest track before dropping a column — ~19% shrink headroom. */
export const FLUID_CARD_MIN_REM = 13
/** Tailwind `gap-4`. */
export const FLUID_CARD_GAP_PX = 16

export const FLUID_CARD_GRID_GAP_CLASSNAME = "gap-4"

function remToPx(rem: number): number {
  if (typeof window === "undefined") return rem * 16
  const root = parseFloat(getComputedStyle(document.documentElement).fontSize)
  return rem * (Number.isFinite(root) && root > 0 ? root : 16)
}

/** Pick a track width in [min, max] that packs as many columns as possible and fills the row. */
export function computeFluidCardTrackPx(
  containerWidth: number,
  gapPx = FLUID_CARD_GAP_PX,
  minPx = remToPx(FLUID_CARD_MIN_REM),
  maxPx = remToPx(FLUID_CARD_MAX_REM),
): number {
  if (containerWidth <= 0) return maxPx
  const cols = Math.max(1, Math.floor((containerWidth + gapPx) / (minPx + gapPx)))
  const filled = (containerWidth - gapPx * (cols - 1)) / cols
  if (filled < minPx) return Math.min(maxPx, containerWidth)
  return Math.min(maxPx, filled)
}

/** Drawer / panel width spanning two card tracks plus the gap between them. */
export function computeTwoCardSpanPx(containerWidth: number, gapPx = FLUID_CARD_GAP_PX): number {
  const track = computeFluidCardTrackPx(containerWidth, gapPx)
  return Math.min(containerWidth, track * 2 + gapPx)
}

/**
 * Card list grid that shrinks tracks within [13rem, 16rem] so a near-miss
 * third column still fits and the row stays edge-to-edge when possible.
 */
export function FluidCardGrid({
  children,
  className,
}: {
  children: ReactNode
  className?: string
}) {
  const ref = useRef<HTMLDivElement>(null)
  const [trackPx, setTrackPx] = useState(() => remToPx(FLUID_CARD_MAX_REM))

  useEffect(() => {
    const node = ref.current
    if (!node) return

    const update = () => {
      setTrackPx(computeFluidCardTrackPx(node.getBoundingClientRect().width))
    }
    update()
    const observer = new ResizeObserver(update)
    observer.observe(node)
    return () => observer.disconnect()
  }, [])

  const style: CSSProperties = {
    gridTemplateColumns: `repeat(auto-fill, minmax(min(100%, ${trackPx}px), ${trackPx}px))`,
  }

  return (
    <div
      ref={ref}
      data-fluid-card-grid=""
      className={cn("grid w-full min-w-0", FLUID_CARD_GRID_GAP_CLASSNAME, className)}
      style={style}
    >
      {children}
    </div>
  )
}
