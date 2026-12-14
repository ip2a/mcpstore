import { useMemo, useState } from "react"

const PAGE_SIZES = [10, 20, 50, 100] as const
export type PageSize = (typeof PAGE_SIZES)[number]

export function usePagination(initialPageSize: PageSize = 20) {
  const [pageSize, setPageSize] = useState<PageSize>(initialPageSize)
  const [page, setPage] = useState(0)

  function changePageSize(value: string) {
    setPageSize(Number(value) as PageSize)
    setPage(0)
  }

  function nextPage() {
    setPage((prev) => prev + 1)
  }

  function prevPage() {
    setPage((prev) => Math.max(0, prev - 1))
  }

  function resetPage() {
    setPage(0)
  }

  return {
    page,
    pageSize,
    offset: page * pageSize,
    pageSizes: PAGE_SIZES,
    changePageSize,
    nextPage,
    prevPage,
    resetPage,
    setPage,
  }
}

export function getPaginationInfo(
  offset: number,
  itemsLength: number,
  total: number,
  pageSize: number,
) {
  const from = total === 0 ? 0 : offset + 1
  const to = Math.min(offset + itemsLength, total)
  const pageCount = Math.max(1, Math.ceil(total / Math.max(pageSize, 1)))

  return { from, to, pageCount }
}

/** Props shaped for `<PaginationControls {...pager} />`. */
export interface PagerProps {
  from: number
  to: number
  total: number
  page: number
  pageCount: number
  pageSize: number
  pageSizes: readonly number[]
  onPageSizeChange: (value: string) => void
  onPrevPage: () => void
  onNextPage: () => void
}

/**
 * Client-side paging over an already-loaded list. `resetKeys` is compared by
 * value, so callers can pass filters/sort state directly without memoizing;
 * the page snaps back to the first page when any of them changes and never
 * points past the last page.
 */
export function usePagedList<T>(
  items: readonly T[],
  resetKeys: readonly unknown[] = [],
  initialPageSize: PageSize = 20,
) {
  const [pageSize, setPageSize] = useState<PageSize>(initialPageSize)
  const [page, setPage] = useState(0)
  const resetKey = resetKeys.map((key) => String(key)).join("\u0000")
  const [prevResetKey, setPrevResetKey] = useState(resetKey)
  if (prevResetKey !== resetKey) {
    setPrevResetKey(resetKey)
    setPage(0)
  }

  const pageCount = Math.max(1, Math.ceil(items.length / Math.max(pageSize, 1)))
  const currentPage = Math.min(page, pageCount - 1)
  if (currentPage !== page) setPage(currentPage)

  const pageItems = useMemo(() => {
    const start = currentPage * pageSize
    return items.slice(start, start + pageSize)
  }, [items, currentPage, pageSize])

  const { from, to } = getPaginationInfo(
    currentPage * pageSize,
    pageItems.length,
    items.length,
    pageSize,
  )

  const pager: PagerProps = {
    from,
    to,
    total: items.length,
    page: currentPage,
    pageCount,
    pageSize,
    pageSizes: PAGE_SIZES,
    onPageSizeChange: (value: string) => {
      setPageSize(Number(value) as PageSize)
      setPage(0)
    },
    onPrevPage: () => setPage(Math.max(currentPage - 1, 0)),
    onNextPage: () => setPage(Math.min(currentPage + 1, pageCount - 1)),
  }

  return { pageItems, pager }
}
