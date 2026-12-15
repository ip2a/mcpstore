import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type PointerEvent as ReactPointerEvent,
} from "react"

const STORAGE_KEY = "mcpstore.sidebar.width"
/** Fired by the settings "reset" button so the sidebar snaps back live. */
export const SIDEBAR_RESET_EVENT = "mcpstore:sidebar-reset"
/**
 * Keep paired with the desktop window default in
 * `satellite/desktop/tauri/src/lib.rs` (`DEFAULT_INNER_WIDTH`): the two must
 * shrink/grow by the same amount so the three-column card grid keeps its
 * content budget. Sidebar 160 + shell 24 + list px-4 32 + 3×256 + 2×16 gap
 * = 1016.
 */
export const SIDEBAR_DEFAULT_PX = 160
/** Icon rail — narrowest draggable width. */
export const SIDEBAR_MIN_PX = 56
export const SIDEBAR_MAX_PX = 240
/** Below this, the bottom bar hides the "mcpstore" label and centers the logo alone. */
export const SIDEBAR_LABEL_MIN_PX = 152

type DragState = {
  id: number
  type: string
  start: number
  offset: number
  raw: number
  pointer: number
  time: number
}

function clamp(value: number, lower: number, upper: number) {
  return Math.max(lower, Math.min(upper, value))
}

function readPreferred(): number {
  try {
    const raw = localStorage.getItem(STORAGE_KEY)
    if (raw == null) return SIDEBAR_DEFAULT_PX
    const n = Number(raw)
    if (!Number.isFinite(n)) return SIDEBAR_DEFAULT_PX
    return clamp(Math.round(n), SIDEBAR_MIN_PX, SIDEBAR_MAX_PX)
  } catch {
    return SIDEBAR_DEFAULT_PX
  }
}

function writePreferred(value: number) {
  try {
    localStorage.setItem(STORAGE_KEY, String(Math.round(value)))
  } catch {
    /* ignore quota / private mode */
  }
}

function legal(value: number) {
  return clamp(value, SIDEBAR_MIN_PX, SIDEBAR_MAX_PX)
}

/** Only the portion beyond a limit is resisted. The edge follows the pointer inside it. */
function rubber(value: number) {
  const bounded = legal(value)
  const excess = value - bounded
  return bounded + Math.sign(excess) * 15 * (1 - Math.exp(-Math.abs(excess) / 35))
}

/**
 * Elastic right-edge resize for the left sidebar — physics from elastic panel scaling demo
 * (rubber + spring). No visible handle glyph.
 */
export function useElasticSidebarWidth() {
  const [preferred, setPreferred] = useState(readPreferred)
  const [display, setDisplay] = useState(preferred)
  const [dragging, setDragging] = useState(false)

  const preferredRef = useRef(preferred)
  const displayRef = useRef(display)
  const targetRef = useRef(preferred)
  const velocityRef = useRef(0)
  const dragRef = useRef<DragState | null>(null)
  const rafRef = useRef(0)
  const lastRef = useRef(0)
  const mediaRef = useRef(
    typeof window !== "undefined" ? window.matchMedia("(prefers-reduced-motion: reduce)") : null,
  )
  const handleRef = useRef<HTMLDivElement | null>(null)
  const asideRef = useRef<HTMLElement | null>(null)

  preferredRef.current = preferred
  displayRef.current = display

  const reduced = () => mediaRef.current?.matches ?? false

  const paint = useCallback(() => {
    setDisplay(displayRef.current)
  }, [])

  const persist = useCallback((value: number) => {
    const next = legal(value)
    targetRef.current = next
    preferredRef.current = next
    setPreferred(next)
    writePreferred(next)
  }, [])

  const wake = useCallback(() => {
    const tick = (now: number) => {
      rafRef.current = 0
      const dt = Math.min((now - lastRef.current) / 1000 || 1 / 60, 1 / 30)
      lastRef.current = now
      const drag = dragRef.current
      const target = targetRef.current
      let position = displayRef.current
      let velocity = velocityRef.current

      if (reduced()) {
        position = drag ? legal(drag.raw) : target
        velocity = 0
        displayRef.current = position
        velocityRef.current = velocity
        paint()
        return
      }

      if (!drag) {
        for (let i = 0; i < 4; i++) {
          const step = dt / 4
          velocity += (target - position) * 400 * step - velocity * 26 * step
          position += velocity * step
        }
      }

      displayRef.current = position
      velocityRef.current = velocity
      paint()

      const moving = Math.abs(target - position) > 0.01 || Math.abs(velocity) > 0.05
      if (!drag && moving) {
        rafRef.current = requestAnimationFrame(tick)
      } else if (!drag) {
        displayRef.current = target
        velocityRef.current = 0
        paint()
      }
    }

    if (reduced()) {
      if (rafRef.current) cancelAnimationFrame(rafRef.current)
      rafRef.current = 0
      tick(performance.now())
      return
    }
    if (!rafRef.current) {
      lastRef.current = performance.now()
      rafRef.current = requestAnimationFrame(tick)
    }
  }, [paint])

  const setTarget = useCallback(
    (value: number) => {
      persist(value)
      wake()
    },
    [persist, wake],
  )

  const release = useCallback(
    (cancel = false) => {
      const previous = dragRef.current
      if (!previous) return
      dragRef.current = null
      setDragging(false)
      velocityRef.current = 0
      if (cancel) {
        targetRef.current = previous.start
        preferredRef.current = previous.start
        setPreferred(previous.start)
      } else {
        persist(targetRef.current)
      }
      const handle = handleRef.current
      if (handle?.hasPointerCapture(previous.id)) {
        handle.releasePointerCapture(previous.id)
      }
      wake()
    },
    [persist, wake],
  )

  useEffect(() => {
    if (!dragRef.current && !rafRef.current) {
      displayRef.current = preferred
      targetRef.current = preferred
      setDisplay(preferred)
    }
  }, [preferred])

  useEffect(() => {
    const onMove = (event: PointerEvent) => {
      const drag = dragRef.current
      if (!drag || event.pointerId !== drag.id) return
      const aside = asideRef.current
      if (!aside) return
      const rect = aside.getBoundingClientRect()
      const local = event.clientX - rect.left
      const nextRaw = local - drag.offset
      drag.raw = nextRaw
      drag.pointer = local
      drag.time = performance.now()
      targetRef.current = legal(nextRaw)
      displayRef.current = reduced() ? targetRef.current : rubber(nextRaw)
      paint()
      wake()
    }

    const onUp = (event: PointerEvent) => {
      if (event.pointerId === dragRef.current?.id) release()
    }
    const onCancel = (event: PointerEvent) => {
      if (event.pointerId === dragRef.current?.id) release(true)
    }

    window.addEventListener("pointermove", onMove)
    window.addEventListener("pointerup", onUp)
    window.addEventListener("pointercancel", onCancel)
    return () => {
      window.removeEventListener("pointermove", onMove)
      window.removeEventListener("pointerup", onUp)
      window.removeEventListener("pointercancel", onCancel)
    }
  }, [paint, release, wake])

  useEffect(() => {
    return () => {
      if (rafRef.current) cancelAnimationFrame(rafRef.current)
    }
  }, [])

  const onPointerDown = useCallback((event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== 0 || dragRef.current) return
    event.preventDefault()
    const aside = asideRef.current
    if (!aside) return
    const rect = aside.getBoundingClientRect()
    const pointer = event.clientX - rect.left
    const position = displayRef.current
    dragRef.current = {
      id: event.pointerId,
      type: event.pointerType,
      start: targetRef.current,
      offset: pointer - position,
      raw: position,
      pointer,
      time: performance.now(),
    }
    targetRef.current = legal(position)
    velocityRef.current = 0
    event.currentTarget.setPointerCapture(event.pointerId)
    setDragging(true)
  }, [])

  const onLostPointerCapture = useCallback(() => {
    release()
  }, [release])

  const onDoubleClick = useCallback(() => {
    setTarget(SIDEBAR_DEFAULT_PX)
  }, [setTarget])

  const onKeyDown = useCallback(
    (event: KeyboardEvent) => {
      const step = event.shiftKey ? 24 : 8
      const values: Record<string, number> = {
        ArrowLeft: targetRef.current - step,
        ArrowRight: targetRef.current + step,
        Home: SIDEBAR_MIN_PX,
        End: SIDEBAR_MAX_PX,
        Escape: dragRef.current ? dragRef.current.start : SIDEBAR_DEFAULT_PX,
      }
      if (!(event.key in values)) return
      event.preventDefault()
      if (event.key === "Escape" && dragRef.current) release(true)
      else setTarget(values[event.key])
    },
    [release, setTarget],
  )

  useEffect(() => {
    function onReset() {
      try {
        localStorage.removeItem(STORAGE_KEY)
      } catch {
        /* ignore */
      }
      setTarget(SIDEBAR_DEFAULT_PX)
    }
    window.addEventListener(SIDEBAR_RESET_EVENT, onReset)
    return () => window.removeEventListener(SIDEBAR_RESET_EVENT, onReset)
  }, [setTarget])

  return {
    preferred,
    displayWidth: display,
    interacting: dragging || Math.abs(display - preferred) > 0.5,
    asideRef,
    handleProps: {
      ref: handleRef,
      role: "separator" as const,
      tabIndex: 0,
      "aria-orientation": "vertical" as const,
      "aria-valuemin": SIDEBAR_MIN_PX,
      "aria-valuemax": SIDEBAR_MAX_PX,
      "aria-valuenow": Math.round(preferred),
      "aria-valuetext": `${Math.round(preferred)} pixels`,
      onPointerDown,
      onLostPointerCapture,
      onDoubleClick,
      onKeyDown,
    },
  }
}
