// The path browser, copied for the mcpfs snapshot view. The chrome — nav
// strip, breadcrumb collapsing, parent + current panes, row styling — is the
// shared component's, unchanged. Three things differ: entries come from the
// publish manifest (`/mcpfs/list`) instead of the live disk, so files are
// listed; navigation cannot climb above the published root; and a file row is
// displayed, never executed.
import { Fragment, useLayoutEffect, useMemo, useRef, useState } from "react"
import { useQuery } from "@tanstack/react-query"
import {
  ArrowUpIcon,
  ChevronRightIcon,
  FileArchiveIcon,
  FileAudioIcon,
  FileBracesIcon,
  FileCodeIcon,
  FileCogIcon,
  FileIcon,
  FileImageIcon,
  FileSpreadsheetIcon,
  FileTerminalIcon,
  FileTextIcon,
  FileVideoIcon,
  FolderIcon,
  RefreshCwIcon,
} from "lucide-react"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import {
  Breadcrumb,
  BreadcrumbEllipsis,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbList,
  BreadcrumbPage,
  BreadcrumbSeparator,
} from "@/components/ui/breadcrumb"
import { Button } from "@/components/ui/button"
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu"
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty"
import { ScrollArea } from "@/components/ui/scroll-area"
import { Separator } from "@/components/ui/separator"
import { Spinner } from "@/components/ui/spinner"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"
import { appApi } from "@/lib/api/client"

type PathCrumb = {
  label: string
  path: string
}

type CollapsedPathCrumbs = {
  leading: PathCrumb[]
  hidden: PathCrumb[]
  trailing: PathCrumb[]
}

type SnapshotListing = {
  path: string
  parent: string | null
  directories: { name: string; path: string; directory: boolean }[]
}

const BREADCRUMB_GAP_PX = 6

function pathCrumbs(path: string): PathCrumb[] {
  const windowsPath = /^[A-Za-z]:[\\/]/.test(path)
  const separator = windowsPath ? "\\" : "/"
  const segments = path.split(/[\\/]+/).filter(Boolean)
  // The snapshot browser's paths are display paths (`~/.mcpstore/...`) that
  // this endpoint handed out, rooted at the scope: `~/.mcpstore/mcpfs/store`,
  // `~/.mcpstore/mcpfs/agent-<id>`. Split the fixed `~/.mcpstore/mcpfs/<scope>`
  // off first so the breadcrumb starts at the scope itself — the root of the
  // published directory — instead of at the machine's home.
  const tilde = path.startsWith("~/")
  const windowsPrefix = path.startsWith("\\\\")
  const absolute = !tilde && !windowsPrefix && path.startsWith("/")
  const withoutPrefix = tilde || windowsPrefix || absolute ? segments.slice(1) : segments
  const prefix = tilde ? "~/" : windowsPrefix ? "\\\\" : absolute ? "/" : ""
  // `~/.mcpstore/mcpfs` + scope name: the first two segments after the
  // machine prefix belong to the publish root, not to the browsing scope.
  const rootDepth =
    withoutPrefix.length > 1 && withoutPrefix[0] === ".mcpstore" && withoutPrefix[1] === "mcpfs"
      ? 2
      : 0
  const scopeSegments = withoutPrefix.slice(rootDepth)

  if (windowsPath) {
    return scopeSegments.map((segment, index) => ({
      label: segment,
      path: `${segments.slice(0, segments.length - scopeSegments.length + index + 1).join(separator)}${index === 0 ? separator : ""}`,
    }))
  }

  return scopeSegments.map((segment, index) => ({
    label: segment,
    path:
      prefix +
      withoutPrefix.slice(0, withoutPrefix.length - scopeSegments.length + index + 1).join("/"),
  }))
}

function toCollapsedPathCrumbs(
  crumbs: PathCrumb[],
  leadingCount: number,
  trailingCount: number,
): CollapsedPathCrumbs {
  if (trailingCount === 0) {
    return { leading: crumbs.slice(0, leadingCount), hidden: [], trailing: [] }
  }

  return {
    leading: crumbs.slice(0, leadingCount),
    hidden: crumbs.slice(leadingCount, crumbs.length - trailingCount),
    trailing: crumbs.slice(crumbs.length - trailingCount),
  }
}

function initialCollapsedPathCrumbs(crumbs: PathCrumb[]): CollapsedPathCrumbs {
  if (crumbs.length <= 2) return { leading: crumbs, hidden: [], trailing: [] }
  return {
    leading: [crumbs[0]],
    hidden: crumbs.slice(1, -1),
    trailing: [crumbs[crumbs.length - 1]],
  }
}

function collapsedPathWidth(
  itemWidths: number[],
  separatorWidth: number,
  ellipsisWidth: number,
  leadingCount: number,
  trailingCount: number,
) {
  const totalItems = itemWidths.length
  const hiddenCount = totalItems - leadingCount - trailingCount
  const leadingWidth = itemWidths.slice(0, leadingCount).reduce((sum, width) => sum + width, 0)
  const trailingWidth = itemWidths
    .slice(totalItems - trailingCount)
    .reduce((sum, width) => sum + width, 0)
  const visibleNodes = leadingCount + trailingCount + (hiddenCount > 0 ? 1 : 0)
  const separatorNodes = Math.max(0, visibleNodes - 1)
  const flexChildren = visibleNodes + separatorNodes

  return (
    leadingWidth +
    trailingWidth +
    separatorNodes * separatorWidth +
    (hiddenCount > 0 ? ellipsisWidth : 0) +
    Math.max(0, flexChildren - 1) * BREADCRUMB_GAP_PX
  )
}

function computeCollapsedPathCrumbs(
  crumbs: PathCrumb[],
  itemWidths: number[],
  separatorWidth: number,
  ellipsisWidth: number,
  availableWidth: number,
): CollapsedPathCrumbs {
  const totalItems = crumbs.length
  if (totalItems === 0) return { leading: [], hidden: [], trailing: [] }
  if (totalItems === 1) return { leading: crumbs, hidden: [], trailing: [] }
  if (availableWidth <= 0) return initialCollapsedPathCrumbs(crumbs)

  const safeWidth = Math.max(0, availableWidth - 4)
  const minimum = initialCollapsedPathCrumbs(crumbs)

  for (let trailingCount = 0; trailingCount <= Math.min(3, totalItems - 1); trailingCount += 1) {
    for (let leadingCount = totalItems - trailingCount; leadingCount >= 1; leadingCount -= 1) {
      const hiddenCount = totalItems - leadingCount - trailingCount
      if (hiddenCount < 0) continue

      if (
        collapsedPathWidth(itemWidths, separatorWidth, ellipsisWidth, leadingCount, trailingCount) >
        safeWidth
      ) {
        continue
      }

      return toCollapsedPathCrumbs(crumbs, leadingCount, trailingCount)
    }
  }

  return minimum
}

function collapsedStatesEqual(left: CollapsedPathCrumbs, right: CollapsedPathCrumbs) {
  return (
    left.leading.length === right.leading.length &&
    left.hidden.length === right.hidden.length &&
    left.trailing.length === right.trailing.length &&
    left.leading.every((crumb, index) => crumb.path === right.leading[index]?.path) &&
    left.hidden.every((crumb, index) => crumb.path === right.hidden[index]?.path) &&
    left.trailing.every((crumb, index) => crumb.path === right.trailing[index]?.path)
  )
}

function PathBreadcrumbNav({
  slotRef,
  rowRef,
  crumbs,
  layoutSeed,
  onNavigate,
}: {
  slotRef: React.RefObject<HTMLDivElement | null>
  rowRef: React.RefObject<HTMLDivElement | null>
  crumbs: PathCrumb[]
  layoutSeed: string
  onNavigate: (path: string) => void
}) {
  const { t } = useI18n()
  const listRef = useRef<HTMLOListElement>(null)
  const measureRef = useRef<HTMLDivElement>(null)
  const [collapsed, setCollapsed] = useState<CollapsedPathCrumbs>(() =>
    initialCollapsedPathCrumbs(crumbs),
  )
  const crumbKey = crumbs.map((crumb) => crumb.path).join("|")

  useLayoutEffect(() => {
    setCollapsed(initialCollapsedPathCrumbs(crumbs))
  }, [crumbKey, crumbs, layoutSeed])

  useLayoutEffect(() => {
    const slot = slotRef.current
    const row = rowRef.current
    const measure = measureRef.current
    if (!slot || !row || !measure || crumbs.length === 0) return

    let frame = 0
    let cancelled = false

    const measureAndUpdate = () => {
      if (cancelled) return

      const availableWidth = slot.clientWidth
      if (availableWidth <= 0) {
        frame += 1
        if (frame <= 8) requestAnimationFrame(measureAndUpdate)
        return
      }

      const separator = measure.querySelector("[data-path-crumb-separator]")
      const ellipsis = measure.querySelector("[data-path-crumb-ellipsis]")
      if (!separator || !ellipsis) return

      const separatorWidth = separator.getBoundingClientRect().width
      const ellipsisWidth = ellipsis.getBoundingClientRect().width
      const itemWidths = Array.from(measure.querySelectorAll("[data-path-crumb-item]")).map(
        (element) => element.getBoundingClientRect().width,
      )

      if (itemWidths.length !== crumbs.length) return

      const next = computeCollapsedPathCrumbs(
        crumbs,
        itemWidths,
        separatorWidth,
        ellipsisWidth,
        availableWidth,
      )

      setCollapsed((current) => (collapsedStatesEqual(current, next) ? current : next))

      requestAnimationFrame(() => {
        if (cancelled) return
        const list = listRef.current
        if (!list || crumbs.length <= 2) return

        const minimum = initialCollapsedPathCrumbs(crumbs)
        if (list.scrollWidth <= slot.clientWidth + 1) return

        setCollapsed((current) => (collapsedStatesEqual(current, minimum) ? current : minimum))
      })
    }

    measureAndUpdate()

    const observer = new ResizeObserver(measureAndUpdate)
    observer.observe(row)
    observer.observe(slot)

    return () => {
      cancelled = true
      observer.disconnect()
    }
  }, [crumbKey, crumbs, layoutSeed, rowRef, slotRef])

  function renderCrumb(crumb: PathCrumb, isCurrent: boolean) {
    return (
      <BreadcrumbItem className="max-w-full min-w-0 shrink">
        {isCurrent ? (
          <BreadcrumbPage className="block truncate">{crumb.label}</BreadcrumbPage>
        ) : (
          <BreadcrumbLink asChild>
            <button
              type="button"
              className="block max-w-full cursor-pointer truncate transition-colors hover:text-blue-500 hover:underline"
              onClick={() => onNavigate(crumb.path)}
            >
              {crumb.label}
            </button>
          </BreadcrumbLink>
        )}
      </BreadcrumbItem>
    )
  }

  const { leading, hidden, trailing } = collapsed

  return (
    <>
      <div
        ref={measureRef}
        aria-hidden
        className="pointer-events-none invisible absolute top-0 left-0 flex items-center gap-1.5 text-sm text-muted-foreground"
      >
        {crumbs.map((crumb) => (
          <span key={crumb.path} data-path-crumb-item className="inline-flex whitespace-nowrap">
            {crumb.label}
          </span>
        ))}
        <span data-path-crumb-separator className="inline-flex items-center [&>svg]:size-3.5">
          <ChevronRightIcon />
        </span>
        <span data-path-crumb-ellipsis className="inline-flex size-5 items-center justify-center">
          <BreadcrumbEllipsis />
        </span>
      </div>

      <Breadcrumb className="min-w-0 w-full max-w-full">
        <BreadcrumbList ref={listRef} className="max-w-full flex-nowrap overflow-hidden">
          {leading.map((crumb, index) => (
            <Fragment key={crumb.path}>
              {index > 0 ? <BreadcrumbSeparator className="shrink-0" /> : null}
              {renderCrumb(
                crumb,
                trailing.length === 0 && hidden.length === 0 && index === leading.length - 1,
              )}
            </Fragment>
          ))}
          {hidden.length ? (
            <>
              <BreadcrumbSeparator className="shrink-0" />
              <BreadcrumbItem className="shrink-0">
                <DropdownMenu>
                  <DropdownMenuTrigger asChild>
                    <button
                      type="button"
                      className="flex size-5 cursor-pointer items-center justify-center rounded-md transition-colors hover:text-blue-500"
                      aria-label={t("pathBrowserShowCollapsedSegments")}
                    >
                      <BreadcrumbEllipsis />
                    </button>
                  </DropdownMenuTrigger>
                  <DropdownMenuContent align="start" className="max-w-sm">
                    {hidden.map((crumb) => (
                      <DropdownMenuItem key={crumb.path} onClick={() => onNavigate(crumb.path)}>
                        <span className="truncate">{crumb.label}</span>
                      </DropdownMenuItem>
                    ))}
                  </DropdownMenuContent>
                </DropdownMenu>
              </BreadcrumbItem>
            </>
          ) : null}
          {trailing.map((crumb, index) => (
            <Fragment key={crumb.path}>
              <BreadcrumbSeparator className="shrink-0" />
              {renderCrumb(crumb, index === trailing.length - 1)}
            </Fragment>
          ))}
        </BreadcrumbList>
      </Breadcrumb>
    </>
  )
}

function PathNavButton({ className, ...props }: React.ComponentProps<typeof Button>) {
  return (
    <Button
      type="button"
      variant="outline"
      size="icon"
      className={cn("size-8 shrink-0 rounded-none shadow-xs", className)}
      {...props}
    />
  )
}

function entryLabel(path: string) {
  const normalized = path.replace(/[\\/]+$/, "")
  const segments = normalized.split(/[\\/]+/).filter(Boolean)
  return segments.at(-1) ?? path
}

function snapshotIcon(entry: SnapshotListing["directories"][number]) {
  if (entry.directory) return FolderIcon
  const name = entry.name.toLowerCase()
  if (/\.(json[cl5]?|ndjson|md|mdx|markdown)$/.test(name)) return FileBracesIcon
  // Published tool wrappers and the root search script need no extension on Unix.
  const relative = entry.path.replace(/^~\/\.mcpstore\/mcpfs\/[^/]+\//, "")
  if (
    /^(?:[^/]+\/)?tools\/[^/]+$/.test(relative) ||
    relative === "search" ||
    /\.(sh|bash|zsh|fish|ps1|cmd|bat|py|rb|pl|[cm]?js)$/.test(name)
  )
    return FileTerminalIcon
  if (/\.(tsx?|jsx|rs|go|java|c|cpp|h|css|html?|xml|sql)$/.test(name)) return FileCodeIcon
  if (/\.(ya?ml|toml|ini|conf|cfg|env)$/.test(name)) return FileCogIcon
  if (/\.(csv|tsv|xlsx?|ods)$/.test(name)) return FileSpreadsheetIcon
  if (/\.(png|jpe?g|gif|svg|webp|avif|ico|bmp|tiff?)$/.test(name)) return FileImageIcon
  if (/\.(mp3|wav|ogg|flac|aac|m4a)$/.test(name)) return FileAudioIcon
  if (/\.(mp4|webm|mov|mkv|avi)$/.test(name)) return FileVideoIcon
  if (/\.(zip|tar|gz|tgz|bz2|xz|7z|rar)$/.test(name)) return FileArchiveIcon
  if (/\.(txt|log|pdf|docx?|rtf)$/.test(name) || /^(readme|license|notice)$/.test(name))
    return FileTextIcon
  return FileIcon
}

/**
 * One row of a pane. A directory selects — in the list pane this previews its
 * contents on the other side, in the detail pane it drills in — and a file is
 * displayed only.
 */
function SnapshotEntry({
  entry,
  isCurrent,
  onSelect,
}: {
  entry: { name: string; path: string; directory: boolean }
  isCurrent: boolean
  onSelect: (path: string) => void
}) {
  const rowClass =
    "flex h-9 w-full min-w-0 items-center justify-start gap-2 rounded-md px-3 text-sm font-normal"
  const Icon = snapshotIcon(entry)
  const label = (
    <>
      <Icon aria-hidden="true" className="size-4 shrink-0" />
      <span className="min-w-0 truncate">{entry.name}</span>
    </>
  )
  return entry.directory ? (
    <Button
      type="button"
      variant={isCurrent ? "secondary" : "ghost"}
      aria-current={isCurrent ? "true" : undefined}
      className={rowClass}
      onClick={() => onSelect(entry.path)}
    >
      {label}
    </Button>
  ) : (
    <div className={rowClass} title={entry.path}>
      {label}
    </div>
  )
}

function EntryList({
  entries,
  currentPath,
  emptyTitle,
  emptyDescription,
  isLoading,
  onSelect,
}: {
  entries: { name: string; path: string; directory: boolean }[]
  currentPath?: string | null
  emptyTitle?: string
  emptyDescription: string
  isLoading: boolean
  onSelect: (path: string) => void
}) {
  const { t } = useI18n()

  if (isLoading) {
    return (
      <div className="flex min-h-24 items-center justify-center gap-2 text-sm text-muted-foreground">
        <Spinner />
        {t("pathBrowserLoadingDirectories")}
      </div>
    )
  }

  if (!entries.length) {
    return (
      <Empty className="min-h-24 border-0">
        <EmptyHeader>
          <EmptyTitle>{emptyTitle ?? t("pathBrowserNoDirectories")}</EmptyTitle>
          <EmptyDescription>{emptyDescription}</EmptyDescription>
        </EmptyHeader>
      </Empty>
    )
  }

  return (
    <div className="flex flex-col gap-0.5 p-1.5">
      {entries.map((entry) => {
        const isCurrent = currentPath != null && entryLabel(entry.path) === entryLabel(currentPath)
        return (
          <SnapshotEntry
            key={entry.path}
            entry={entry}
            isCurrent={isCurrent && entry.directory}
            onSelect={onSelect}
          />
        )
      })}
    </div>
  )
}

export function McpfsPathBrowser({ scopeId }: { scopeId: string }) {
  const { t } = useI18n()
  const rootPath = `~/.mcpstore/mcpfs/${scopeId === "store" ? "store" : `agent-${scopeId}`}`
  const [previewPath, setPreviewPath] = useState<string | null>(null)
  const displayedPath = previewPath ?? rootPath
  const parentPath = previewPath ? previewPath.slice(0, previewPath.lastIndexOf("/")) : null
  const path = parentPath ?? rootPath
  const rowRef = useRef<HTMLDivElement>(null)
  const breadcrumbSlotRef = useRef<HTMLDivElement>(null)

  const listing = useQuery({
    queryKey: ["mcpfs", "listing", scopeId, path],
    queryFn: () =>
      appApi<SnapshotListing>(
        `/mcpfs/list?scope=${encodeURIComponent(scopeId)}${path ? `&path=${encodeURIComponent(path)}` : ""}`,
      ),
  })

  const layoutSeed = `${listing.fetchStatus}:${displayedPath}`
  const entries = listing.data?.directories ?? []

  function navigate(next: string) {
    setPreviewPath(next === rootPath ? null : next)
  }

  const crumbs = useMemo(() => pathCrumbs(displayedPath), [displayedPath])

  return (
    <section className="flex min-h-0 flex-1 flex-col gap-2" aria-label={t("pathBrowserLabel")}>
      <div ref={rowRef} className="flex min-w-0 shrink-0 items-center gap-2">
        <nav
          className="flex min-w-0 flex-1 basis-0 items-stretch overflow-hidden rounded-lg border border-border shadow-xs"
          aria-label={t("pathBrowserNavigation")}
        >
          <PathNavButton
            className="rounded-l-lg border-0 border-r border-border"
            aria-label={t("pathBrowserParentDirectory")}
            disabled={!parentPath || listing.isFetching}
            onClick={() => parentPath && navigate(parentPath)}
          >
            <ArrowUpIcon />
          </PathNavButton>

          <div
            ref={breadcrumbSlotRef}
            className="relative flex min-w-0 flex-1 basis-0 items-center overflow-hidden bg-muted px-3"
          >
            <PathBreadcrumbNav
              slotRef={breadcrumbSlotRef}
              rowRef={rowRef}
              crumbs={crumbs}
              layoutSeed={layoutSeed}
              onNavigate={navigate}
            />
          </div>

          <PathNavButton
            className="rounded-r-lg border-0 border-l border-border"
            aria-label={t("refresh")}
            disabled={listing.isFetching}
            onClick={() => void listing.refetch()}
          >
            {listing.isFetching ? <Spinner /> : <RefreshCwIcon />}
          </PathNavButton>
        </nav>
      </div>

      {listing.isError ? (
        <Alert variant="destructive">
          <AlertTitle>{t("pathBrowserCannotOpenDirectory")}</AlertTitle>
          <AlertDescription>{listing.error.message}</AlertDescription>
        </Alert>
      ) : (
        <div className="flex min-h-0 flex-1 overflow-hidden rounded-md border">
          <section
            className="flex min-h-0 w-[min(42%,14rem)] min-w-0 shrink-0 flex-col"
            aria-label={t("mcpfsDirectoryPane")}
          >
            <div className="flex min-w-0 items-center gap-2 border-b bg-muted/40 px-2.5 py-1.5">
              <span className="min-w-0 truncate text-xs">{entryLabel(path)}</span>
            </div>
            <ScrollArea className="min-h-0 flex-1">
              <EntryList
                entries={entries.filter((entry) => entry.directory)}
                currentPath={previewPath}
                isLoading={listing.isLoading && !listing.data}
                emptyTitle={t("pathBrowserNoDirectories")}
                emptyDescription={t("mcpfsEmpty")}
                onSelect={navigate}
              />
            </ScrollArea>
          </section>
          <Separator orientation="vertical" />
          <section
            className="flex min-h-0 min-w-0 flex-1 flex-col"
            aria-label={t("pathBrowserCurrentDirectory")}
          >
            <div className="flex min-w-0 items-center gap-2 border-b bg-muted/40 px-2.5 py-1.5">
              <span className="min-w-0 truncate text-xs">{entryLabel(displayedPath)}</span>
            </div>
            <ScrollArea className="min-h-0 flex-1">
              {!previewPath ? (
                <Empty className="min-h-24 border-0">
                  <EmptyHeader>
                    <EmptyTitle>{t("mcpfsPickADirectory")}</EmptyTitle>
                    <EmptyDescription>{t("mcpfsPickADirectoryDescription")}</EmptyDescription>
                  </EmptyHeader>
                </Empty>
              ) : (
                <PreviewList scopeId={scopeId} path={previewPath} onDrillIn={navigate} />
              )}
            </ScrollArea>
          </section>
        </div>
      )}
    </section>
  )
}

/** The selected directory's contents, read on demand; a folder drills in. */
function PreviewList({
  scopeId,
  path,
  onDrillIn,
}: {
  scopeId: string
  path: string
  onDrillIn: (path: string) => void
}) {
  const { t } = useI18n()
  const listing = useQuery({
    queryKey: ["mcpfs", "listing", scopeId, path],
    queryFn: () =>
      appApi<SnapshotListing>(
        `/mcpfs/list?scope=${encodeURIComponent(scopeId)}&path=${encodeURIComponent(path)}`,
      ),
  })

  if (listing.isError) {
    return (
      <Alert variant="destructive">
        <AlertTitle>{t("pathBrowserCannotOpenDirectory")}</AlertTitle>
        <AlertDescription>{listing.error.message}</AlertDescription>
      </Alert>
    )
  }

  return (
    <EntryList
      entries={listing.data?.directories ?? []}
      currentPath={null}
      isLoading={listing.isLoading && !listing.data}
      emptyTitle={t("mcpfsEmpty")}
      emptyDescription={t("mcpfsEmpty")}
      onSelect={onDrillIn}
    />
  )
}
