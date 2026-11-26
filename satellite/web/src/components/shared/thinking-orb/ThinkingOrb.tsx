import { useEffect, useRef } from "react"

import { mountThinkingOrb, type ThinkingOrbOptions } from "./ThinkingOrbEngine.js"
import type { MotionController } from "./motion-runtime"

export type { ThinkingOrbOptions }

/** Dissolve Thinking Orb — 180-dot state morph (local/临时.md / dissolve.rselmi.com). */
export function ThinkingOrb({
  options,
  className,
}: {
  options?: ThinkingOrbOptions
  className?: string
}) {
  const host = useRef<HTMLDivElement>(null)
  const controller = useRef<MotionController | null>(null)

  useEffect(() => {
    const instance = mountThinkingOrb(host.current!, options)
    controller.current = instance
    return () => {
      instance.destroy()
      controller.current = null
    }
    // Options are updated below without remounting the state machine.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  useEffect(() => {
    controller.current?.update(options ?? {})
  }, [options])

  return <div ref={host} className={className} data-motion-component="thinking-orb" />
}
