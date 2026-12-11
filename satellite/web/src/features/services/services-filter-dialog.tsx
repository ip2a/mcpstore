import { useState } from "react"
import { ChevronDownIcon, ChevronUpIcon, FishingRodIcon } from "lucide-react"

import {
  DIALOG_DETAIL_ASIDE,
  DIALOG_DETAIL_GRID,
  DIALOG_DETAIL_RAIL,
  DIALOG_SIZE,
} from "@/components/shared/dialog-size"
import { SketchCheckbox } from "@/components/shared/sketch-checkbox"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import type { ServiceDisplayStatus } from "@/features/services/service-display-status"
import type { ServiceSortSpec } from "@/features/services/use-services-list"
import {
  countActiveServiceFilters,
  DEFAULT_STATUS_SORT_PRIORITY,
  SERVICE_STATUS_OPTIONS,
  toggleServiceStatusFilter,
} from "@/features/services/use-services-list"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

const STATUS_LABEL_KEYS: Record<ServiceDisplayStatus, string> = {
  connected: "filterConnected",
  connecting: "filterConnecting",
  disconnected: "filterDisconnected",
  auth_required: "oauthLoginRequiredState",
  error: "filterError",
}

export function ServicesFilterDialog(props: {
  activeFilterCount: number
  hideScopeFilters?: boolean
  onSort?: (value: ServiceSortSpec) => void
  onStatusFilterChange: (value: ServiceDisplayStatus[]) => void
  statusFilter: ServiceDisplayStatus[]
}) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [draftStatus, setDraftStatus] = useState<ServiceDisplayStatus[]>(props.statusFilter)
  const [pendingSort, setPendingSort] = useState<ServiceSortSpec | null>(null)
  const draftFilterCount = countActiveServiceFilters({
    scopeFilter: "all",
    statusFilter: draftStatus,
  })

  function beginDraft() {
    setDraftStatus(props.statusFilter)
    setPendingSort(props.onSort ? null : null)
  }

  function onOpenChange(next: boolean) {
    if (next) beginDraft()
    setOpen(next)
  }

  function confirm() {
    props.onStatusFilterChange(draftStatus)
    if (pendingSort) props.onSort?.(pendingSort)
    setOpen(false)
  }

  function resetDraft() {
    setDraftStatus([])
    setPendingSort(null)
  }

  function moveStatus(index: number, delta: number) {
    if (pendingSort?.by !== "status") return
    const priority = [...pendingSort.priority]
    const next = index + delta
    if (next < 0 || next >= priority.length) return
    ;[priority[index], priority[next]] = [priority[next], priority[index]]
    setPendingSort({ by: "status", priority })
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogTrigger asChild>
        <Button variant="outline" size="sm">
          <FishingRodIcon data-icon="inline-start" />
          {t("filter")}
          {props.activeFilterCount > 0 && (
            <Badge variant="secondary" className="h-5 min-w-5 px-1.5">
              {props.activeFilterCount}
            </Badge>
          )}
        </Button>
      </DialogTrigger>
      <DialogContent
        className={cn(
          "@container flex max-h-none max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none",
          DIALOG_SIZE,
        )}
      >
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[560px]:px-5">
          <DialogTitle>{t("filter")}</DialogTitle>
        </DialogHeader>

        <div className={DIALOG_DETAIL_GRID}>
          <div className={DIALOG_DETAIL_RAIL}>
            <div className="m-auto flex w-full min-w-0 flex-col items-center gap-3">
              <span
                aria-hidden
                className="flex size-16 shrink-0 items-center justify-center text-muted-foreground"
              >
                <FishingRodIcon className="size-16" />
              </span>
              <div className="min-w-0 w-full text-center">
                <p className="truncate font-mono text-base font-semibold">{t("filter")}</p>
              </div>
            </div>
          </div>
          <aside className={DIALOG_DETAIL_ASIDE}>
            <Tabs
              defaultValue="filter"
              className="flex min-h-0 flex-1 flex-col gap-3 @min-[560px]:gap-4"
            >
              <TabsList
                variant="line"
                className="h-9 w-fit max-w-full shrink-0 justify-start overflow-x-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden"
              >
                <TabsTrigger value="filter">{t("filter")}</TabsTrigger>
                {props.onSort ? <TabsTrigger value="sort">{t("sortLabel")}</TabsTrigger> : null}
              </TabsList>

              <TabsContent
                value="filter"
                className="min-h-0 overflow-y-auto [scrollbar-width:none]"
              >
                <div className="flex flex-col gap-6">
                  <fieldset className="min-w-0">
                    <legend className="mb-2 text-sm font-medium">{t("status")}</legend>
                    <div className="flex flex-wrap gap-2">
                      {SERVICE_STATUS_OPTIONS.map((status) => (
                        <SketchCheckbox
                          key={status}
                          className="w-auto"
                          checked={draftStatus.includes(status)}
                          onCheckedChange={() =>
                            setDraftStatus((current) => toggleServiceStatusFilter(current, status))
                          }
                        >
                          <span title={t(STATUS_LABEL_KEYS[status])}>
                            {t(STATUS_LABEL_KEYS[status])}
                          </span>
                        </SketchCheckbox>
                      ))}
                    </div>
                  </fieldset>
                </div>
              </TabsContent>

              {props.onSort ? (
                <TabsContent
                  value="sort"
                  className="min-h-0 overflow-y-auto [scrollbar-width:none]"
                >
                  <div className="flex flex-col gap-6">
                    <fieldset className="min-w-0">
                      <legend className="mb-2 text-sm font-medium">By Name</legend>
                      <div className="flex flex-wrap gap-2">
                        <SketchCheckbox
                          className="w-auto"
                          checked={pendingSort?.by === "name" && pendingSort.direction === "asc"}
                          onCheckedChange={(checked) => {
                            if (checked) setPendingSort({ by: "name", direction: "asc" })
                          }}
                        >
                          <span title={t("sortNameAsc")}>{t("sortNameAsc")}</span>
                        </SketchCheckbox>
                        <SketchCheckbox
                          className="w-auto"
                          checked={pendingSort?.by === "name" && pendingSort.direction === "desc"}
                          onCheckedChange={(checked) => {
                            if (checked) setPendingSort({ by: "name", direction: "desc" })
                          }}
                        >
                          <span title={t("sortNameDesc")}>{t("sortNameDesc")}</span>
                        </SketchCheckbox>
                      </div>
                    </fieldset>

                    <fieldset className="min-w-0 border-t pt-3">
                      <legend className="mb-2 text-sm font-medium">By Primitive</legend>
                      <div className="grid grid-cols-1 gap-1 @min-[400px]:grid-cols-2">
                        {(
                          [
                            ["tools", "asc"],
                            ["tools", "desc"],
                            ["prompts", "asc"],
                            ["prompts", "desc"],
                            ["resources", "asc"],
                            ["resources", "desc"],
                          ] as const
                        ).map(([kind, direction]) => {
                          const kindLabel =
                            kind === "tools"
                              ? t("navTools")
                              : kind === "prompts"
                                ? t("prompts")
                                : t("resources")
                          const dirLabel =
                            direction === "asc" ? t("sortPrimitiveAsc") : t("sortPrimitiveDesc")
                          return (
                            <SketchCheckbox
                              key={`${kind}-${direction}`}
                              className="w-auto"
                              checked={
                                pendingSort?.by === "primitives" &&
                                pendingSort.kind === kind &&
                                pendingSort.direction === direction
                              }
                              onCheckedChange={(checked) => {
                                if (checked) setPendingSort({ by: "primitives", kind, direction })
                              }}
                            >
                              <span title={`${kindLabel} ${dirLabel}`}>
                                {kindLabel} {dirLabel}
                              </span>
                            </SketchCheckbox>
                          )
                        })}
                      </div>
                    </fieldset>

                    <div className="min-w-0">
                      <div className="relative mb-3 flex items-center gap-2">
                        <div
                          aria-hidden="true"
                          className="absolute inset-x-0 top-1/2 h-px -translate-y-1/2 bg-border"
                        />
                        <span className="relative bg-background pr-2 text-sm font-medium">
                          By Status
                        </span>
                        <SketchCheckbox
                          className="relative ml-auto min-h-0 bg-background py-0 pl-2"
                          checked={pendingSort?.by === "status"}
                          onCheckedChange={(checked) => {
                            if (checked)
                              setPendingSort({
                                by: "status",
                                priority: DEFAULT_STATUS_SORT_PRIORITY,
                              })
                          }}
                        >
                          <span title={t("sortStatus")}>{t("sortStatus")}</span>
                        </SketchCheckbox>
                      </div>
                      {pendingSort?.by === "status" && (
                        <ol className="divide-y divide-border/50">
                          {pendingSort.priority.map((status, index) => (
                            <li key={status} className="flex min-h-10 items-center gap-2 text-sm">
                              <span className="w-4 text-xs text-muted-foreground tabular-nums">
                                {index + 1}
                              </span>
                              <span className="flex-1">{t(STATUS_LABEL_KEYS[status])}</span>
                              <Button
                                size="icon-sm"
                                variant="ghost"
                                disabled={index === 0}
                                aria-label={t("sortMoveUp")}
                                onClick={() => moveStatus(index, -1)}
                              >
                                <ChevronUpIcon />
                              </Button>
                              <Button
                                size="icon-sm"
                                variant="ghost"
                                disabled={index === pendingSort.priority.length - 1}
                                aria-label={t("sortMoveDown")}
                                onClick={() => moveStatus(index, 1)}
                              >
                                <ChevronDownIcon />
                              </Button>
                            </li>
                          ))}
                        </ol>
                      )}
                    </fieldset>
                  </div>
                </TabsContent>
              ) : null}
            </Tabs>
          </aside>
        </div>

        <div className="shrink-0 border-t px-5 py-3.5">
          <DialogFooter className={draftFilterCount > 0 ? "sm:justify-between" : "sm:justify-end"}>
            {draftFilterCount > 0 && (
              <Button type="button" variant="ghost" onClick={resetDraft}>
                {t("reset")}
              </Button>
            )}
            <div className="flex flex-col-reverse gap-2 sm:flex-row">
              <DialogClose asChild>
                <Button type="button" variant="outline">
                  {t("cancel")}
                </Button>
              </DialogClose>
              <Button type="button" onClick={confirm}>
                {t("confirm")}
              </Button>
            </div>
          </DialogFooter>
        </div>
      </DialogContent>
    </Dialog>
  )
}
