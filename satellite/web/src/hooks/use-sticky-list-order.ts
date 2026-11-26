import { useRef } from "react"

/**
 * Freeze list order after the first non-empty paint (sorted by `compare`).
 * Later status flips keep position; brand-new ids append (sorted by `compare`).
 * Change `resetKey` (or remount) to reseal — "reorder next time you enter".
 */
export function useStickyListOrder<T>(
  items: T[],
  getId: (item: T) => string,
  compare: (a: T, b: T) => number,
  resetKey?: string | number | boolean,
): T[] {
  const orderRef = useRef<string[]>([])
  const sealedRef = useRef(false)
  const prevKeyRef = useRef(resetKey)

  if (prevKeyRef.current !== resetKey) {
    prevKeyRef.current = resetKey
    orderRef.current = []
    sealedRef.current = false
  }

  if (!sealedRef.current && items.length > 0) {
    orderRef.current = [...items].sort(compare).map(getId)
    sealedRef.current = true
  }

  const byId = new Map(items.map((item) => [getId(item), item]))
  const ordered: T[] = []

  for (const id of orderRef.current) {
    const item = byId.get(id)
    if (!item) continue
    ordered.push(item)
    byId.delete(id)
  }

  if (byId.size > 0) {
    const newcomers = [...byId.values()].sort(compare)
    for (const item of newcomers) {
      orderRef.current.push(getId(item))
      ordered.push(item)
    }
  }

  return ordered
}
