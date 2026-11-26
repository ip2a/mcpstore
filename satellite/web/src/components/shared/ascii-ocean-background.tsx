import { useEffect, useRef } from "react"
import { useTheme } from "next-themes"

import { cn } from "@/lib/utils"

type AsciiOceanController = {
  update: (opts: Record<string, unknown>) => void
  destroy: () => void
}

/**
 * Decorative ASCII shark ocean (MIT: stackedlol/ascii-sharks).
 * Non-interactive; sits behind settings tab content.
 * Pauses the rAF loop when off-screen or the page is hidden; visuals unchanged while visible.
 */
export function AsciiOceanBackground({ className }: { className?: string }) {
  const hostRef = useRef<HTMLDivElement>(null)
  const ctrlRef = useRef<AsciiOceanController | null>(null)
  const visibleRef = useRef({ inView: true, pageVisible: !document.hidden })
  const { resolvedTheme } = useTheme()
  const theme = resolvedTheme === "dark" ? "dark" : "light"

  useEffect(() => {
    const host = hostRef.current
    if (!host) return

    let cancelled = false
    let resizeObserver: ResizeObserver | undefined
    let intersectionObserver: IntersectionObserver | undefined

    const syncPaused = () => {
      const { inView, pageVisible } = visibleRef.current
      ctrlRef.current?.update({ paused: !inView || !pageVisible })
    }

    const onVisibility = () => {
      visibleRef.current.pageVisible = document.visibilityState === "visible"
      syncPaused()
    }
    document.addEventListener("visibilitychange", onVisibility)

    void import("@/vendor/ascii-ocean.js").then(({ mountAsciiOcean }) => {
      if (cancelled || !hostRef.current) return
      const el = hostRef.current
      const ctrl = mountAsciiOcean(el, {
        showComposer: false,
        theme,
        fishCount: 120,
        height: Math.max(1, el.clientHeight),
        paused: !visibleRef.current.inView || !visibleRef.current.pageVisible,
      }) as AsciiOceanController
      ctrlRef.current = ctrl

      intersectionObserver = new IntersectionObserver(
        ([entry]) => {
          visibleRef.current.inView = entry?.isIntersecting ?? false
          syncPaused()
        },
        { threshold: 0 },
      )
      intersectionObserver.observe(el)

      resizeObserver = new ResizeObserver(() => {
        ctrl.update({ height: Math.max(1, el.clientHeight) })
      })
      resizeObserver.observe(el)

      syncPaused()
    })

    return () => {
      cancelled = true
      document.removeEventListener("visibilitychange", onVisibility)
      intersectionObserver?.disconnect()
      resizeObserver?.disconnect()
      ctrlRef.current?.destroy()
      ctrlRef.current = null
    }
    // Mount once; theme updates via the effect below.
    // eslint-disable-next-line react-hooks/exhaustive-deps -- intentional mount-once
  }, [])

  useEffect(() => {
    ctrlRef.current?.update({ theme })
  }, [theme])

  return (
    <div
      ref={hostRef}
      aria-hidden
      className={cn(
        "pointer-events-none absolute inset-0 z-0 overflow-hidden opacity-[0.34]",
        className,
      )}
    />
  )
}
