import { useState } from "react"
import { ChevronDownIcon, ChevronUpIcon, FishingRodIcon } from "lucide-react"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import { Popover } from "radix-ui"
import { Label } from "@/components/ui/label"
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group"
import type { ServiceDisplayStatus } from "@/features/services/service-display-status"
import type {
  ServicePrimitiveKind,
  ServiceScopeFilter,
  ServiceSortBy,
  ServiceSortDirection,
  ServiceSortSpec,
  ServiceStatusFilter,
} from "@/features/services/use-services-list"
import {
  countActiveServiceFilters,
  DEFAULT_STATUS_SORT_PRIORITY,
  SERVICE_STATUS_OPTIONS,
  toggleServiceStatusFilter,
} from "@/features/services/use-services-list"
import { useI18n } from "@/lib/i18n-context"

const STATUS_LABEL_KEYS: Record<ServiceDisplayStatus, string> = {
  connected: "filterConnected",
  connecting: "filterConnecting",
  disconnected: "filterDisconnected",
  auth_required: "oauthLoginRequiredState",
  error: "filterError",
}
const rowClass = "grid min-w-0 gap-2"
const labelClass = "text-xs font-medium text-muted-foreground"

export function ServicesFilterDialog(props: {
  activeFilterCount: number
  agentFilter?: string
  agentIds?: string[]
  hideScopeFilters?: boolean
  onAgentFilterChange?: (value: string) => void
  onScopeFilterChange?: (value: ServiceScopeFilter) => void
  onSort?: (value: ServiceSortSpec) => void
  onStatusFilterChange: (value: ServiceStatusFilter) => void
  scopeFilter?: ServiceScopeFilter
  statusFilter: ServiceStatusFilter
}) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [draftScope, setDraftScope] = useState<ServiceScopeFilter>(props.scopeFilter ?? "all")
  const [draftAgent, setDraftAgent] = useState(props.agentFilter ?? "")
  const [draftStatus, setDraftStatus] = useState<ServiceStatusFilter>(props.statusFilter)
  const [pendingSort, setPendingSort] = useState<ServiceSortSpec | null>(null)
  const sortBy = pendingSort?.by ?? "name"
  const draftFilterCount = countActiveServiceFilters({
    scopeFilter: props.hideScopeFilters ? "all" : draftScope,
    statusFilter: draftStatus,
  })

  function onOpenChange(next: boolean) {
    if (next) {
      setDraftScope(props.scopeFilter ?? "all")
      setDraftAgent(props.agentFilter ?? "")
      setDraftStatus(props.statusFilter)
      setPendingSort(null)
    }
    setOpen(next)
  }

  function confirm() {
    if (!props.hideScopeFilters) {
      props.onScopeFilterChange?.(draftScope)
      props.onAgentFilterChange?.(draftAgent)
    }
    props.onStatusFilterChange(draftStatus)
    if (pendingSort) props.onSort?.(pendingSort)
    setOpen(false)
  }

  function resetDraft() {
    setDraftScope("all")
    setDraftAgent("")
    setDraftStatus([])
    setPendingSort(null)
  }

  function selectSort(by: ServiceSortBy) {
    if (by === "status") setPendingSort({ by, priority: DEFAULT_STATUS_SORT_PRIORITY })
    else if (by === "primitives") setPendingSort({ by, kind: "tools", direction: "desc" })
    else setPendingSort({ by, direction: "asc" })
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
    <Popover.Root open={open} onOpenChange={onOpenChange}>
      <Popover.Trigger asChild>
        <Button variant="outline" size="sm">
          <FishingRodIcon data-icon="inline-start" />
          {t("filter")}
          {props.activeFilterCount > 0 && (
            <Badge variant="secondary" className="h-5 min-w-5 px-1.5">
              {props.activeFilterCount}
            </Badge>
          )}
        </Button>
      </Popover.Trigger>
      <Popover.Portal>
        <Popover.Content
          align="end"
          sideOffset={8}
          collisionPadding={12}
          aria-label={t("filter")}
          className="@container z-50 flex max-h-(--radix-popover-content-available-height) w-88 max-w-[calc(100vw-1.5rem)] flex-col overflow-hidden rounded-lg border bg-popover text-popover-foreground shadow-md outline-none motion-safe:data-[state=open]:animate-in motion-safe:data-[state=open]:fade-in-0"
        >
          <div className="min-h-0 overflow-y-auto px-4">
            <div className="grid gap-4 py-4">
              {!props.hideScopeFilters && (
                <div className={rowClass}>
                  <Label htmlFor="filter-scope" className={labelClass}>
                    {t("scope")}
                  </Label>
                  <div className="flex flex-wrap gap-2">
                    <Select
                      value={draftScope}
                      onValueChange={(value) => {
                        setDraftScope(value as ServiceScopeFilter)
                        if (value !== "agent") setDraftAgent("")
                      }}
                    >
                      <SelectTrigger id="filter-scope">
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectGroup>
                          <SelectItem value="all">{t("filterAll")}</SelectItem>
                          <SelectItem value="store">{t("store")}</SelectItem>
                          <SelectItem value="agent">{t("agent")}</SelectItem>
                        </SelectGroup>
                      </SelectContent>
                    </Select>
                    {draftScope === "agent" && (
                      <Select
                        value={draftAgent || "all"}
                        onValueChange={(v) => setDraftAgent(v === "all" ? "" : v)}
                      >
                        <SelectTrigger aria-label={t("agent")}>
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectGroup>
                            <SelectItem value="all">{t("filterAll")}</SelectItem>
                            {props.agentIds?.map((id) => (
                              <SelectItem key={id} value={id}>
                                {id}
                              </SelectItem>
                            ))}
                          </SelectGroup>
                        </SelectContent>
                      </Select>
                    )}
                  </div>
                </div>
              )}
              <div className={rowClass} role="group" aria-labelledby="filter-status-label">
                <span id="filter-status-label" className={labelClass}>
                  {t("status")}
                </span>
                <div className="grid gap-x-4 gap-y-1 @min-[320px]:grid-cols-2">
                  {SERVICE_STATUS_OPTIONS.map((status) => (
                    <Label
                      key={status}
                      className="flex min-h-9 cursor-pointer items-center gap-2 font-normal"
                    >
                      <Checkbox
                        checked={draftStatus.includes(status)}
                        onCheckedChange={() =>
                          setDraftStatus((current) => toggleServiceStatusFilter(current, status))
                        }
                      />
                      {t(STATUS_LABEL_KEYS[status])}
                    </Label>
                  ))}
                </div>
              </div>
            </div>
            {props.onSort && (
              <section className={`${rowClass} border-t py-5`}>
                <Label htmlFor="filter-sort" className={labelClass}>
                  {t("sortLabel")}
                </Label>
                <div className="grid min-w-0 gap-3">
                  <div className="flex flex-wrap items-center gap-2">
                    <Select value={sortBy} onValueChange={(v) => selectSort(v as ServiceSortBy)}>
                      <SelectTrigger id="filter-sort">
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectGroup>
                          <SelectItem value="name">{t("sortName")}</SelectItem>
                          <SelectItem value="status">{t("sortStatus")}</SelectItem>
                          <SelectItem value="primitives">{t("sortPrimitives")}</SelectItem>
                        </SelectGroup>
                      </SelectContent>
                    </Select>
                    {pendingSort?.by === "primitives" && (
                      <Select
                        value={pendingSort.kind}
                        onValueChange={(v) =>
                          setPendingSort({ ...pendingSort, kind: v as ServicePrimitiveKind })
                        }
                      >
                        <SelectTrigger aria-label={t("sortPrimitives")}>
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectGroup>
                            <SelectItem value="tools">{t("navTools")}</SelectItem>
                            <SelectItem value="prompts">{t("prompts")}</SelectItem>
                            <SelectItem value="resources">{t("resources")}</SelectItem>
                          </SelectGroup>
                        </SelectContent>
                      </Select>
                    )}
                    {pendingSort?.by !== "status" && (
                      <ToggleGroup
                        type="single"
                        variant="outline"
                        aria-label={t("sortLabel")}
                        value={pendingSort?.direction ?? ""}
                        onValueChange={(v) => {
                          if (!v) return
                          const direction = v as ServiceSortDirection
                          setPendingSort(
                            pendingSort?.by === "primitives"
                              ? { ...pendingSort, direction }
                              : { by: "name", direction },
                          )
                        }}
                      >
                        <ToggleGroupItem value="asc">
                          {t(sortBy === "name" ? "sortNameAsc" : "sortPrimitiveAsc")}
                        </ToggleGroupItem>
                        <ToggleGroupItem value="desc">
                          {t(sortBy === "name" ? "sortNameDesc" : "sortPrimitiveDesc")}
                        </ToggleGroupItem>
                      </ToggleGroup>
                    )}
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
                </div>
              </section>
            )}
          </div>
          <div className="flex shrink-0 items-center justify-end gap-2 border-t px-4 py-3">
            {draftFilterCount > 0 && (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                className="mr-auto"
                onClick={resetDraft}
              >
                {t("reset")}
              </Button>
            )}
            <Popover.Close asChild>
              <Button type="button" size="sm" variant="ghost">
                {t("cancel")}
              </Button>
            </Popover.Close>
            <Button type="button" size="sm" onClick={confirm}>
              {t("confirm")}
            </Button>
          </div>
        </Popover.Content>
      </Popover.Portal>
    </Popover.Root>
  )
}
