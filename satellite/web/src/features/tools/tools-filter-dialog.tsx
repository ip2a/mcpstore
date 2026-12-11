import { useState } from "react"
import { FishingRodIcon } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import {
  DIALOG_DETAIL_GRID,
  DIALOG_DETAIL_RAIL,
  DIALOG_DETAIL_ASIDE,
  DIALOG_SIZE,
} from "@/components/shared/dialog-size"
import { SketchCheckbox } from "@/components/shared/sketch-checkbox"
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
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field"
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import {
  DEFAULT_SERVICE_TABS_PREFS,
  type ServiceTabsPrefs,
} from "@/features/mcp-registry/service-tabs-prefs"
import { useI18n } from "@/lib/i18n-context"
import type { ServiceInstance, ToolVisibilityFilter } from "@/lib/api"
import { cn } from "@/lib/utils"

export type ToolSortBy = "name" | "service"

export function ToolsFilterDialog(props: {
  activeFilterCount: number
  agentIds: string[]
  hideServiceFilter?: boolean
  instanceId: string
  onClearPolicy?: () => void
  onInstanceIdChange: (value: string) => void
  onServiceTabsPrefsChange?: (value: ServiceTabsPrefs) => void
  onSort?: (value: ToolSortBy) => void
  onScopeKeysChange: (value: string[] | null) => void
  onVisibilityFilterChange: (value: ToolVisibilityFilter | "none") => void
  /** Registry noun shown as the sort-group heading. */
  noun: string
  scopeKeys: string[] | null
  scopeInstances: ServiceInstance[]
  serviceTabsPrefs?: ServiceTabsPrefs
  sortBy?: ToolSortBy | null
  visibilityFilter: ToolVisibilityFilter | "none"
}) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [draftVisibility, setDraftVisibility] = useState(props.visibilityFilter)
  const [draftScopes, setDraftScopes] = useState(props.scopeKeys)
  const scopeOptions = [
    { key: "store", label: t("store") },
    ...props.agentIds.map((id) => ({ key: `agent:${id}`, label: `${t("agent")} · ${id}` })),
  ]
  const scopeKeys = scopeOptions.map(({ key }) => key)
  const selected = scopeKeys.filter((key) => draftScopes === null || draftScopes.includes(key))
  const [draftInstanceId, setDraftInstanceId] = useState(props.instanceId)
  const [pendingSort, setPendingSort] = useState<ToolSortBy | null>(null)
  const [draftServiceTabs, setDraftServiceTabs] = useState(
    props.serviceTabsPrefs ?? DEFAULT_SERVICE_TABS_PREFS,
  )

  function beginDraft() {
    setDraftVisibility(props.visibilityFilter)
    setDraftScopes(props.scopeKeys)
    setDraftInstanceId(props.instanceId)
    setPendingSort(props.sortBy ?? null)
    setDraftServiceTabs(props.serviceTabsPrefs ?? DEFAULT_SERVICE_TABS_PREFS)
  }

  function onOpenChange(next: boolean) {
    if (next) beginDraft()
    setOpen(next)
  }

  function confirm() {
    props.onVisibilityFilterChange(draftVisibility)
    props.onScopeKeysChange(draftScopes)
    if (!props.hideServiceFilter) props.onInstanceIdChange(draftInstanceId)
    if (pendingSort) props.onSort?.(pendingSort)
    props.onServiceTabsPrefsChange?.(draftServiceTabs)
    setOpen(false)
  }

  function resetDraft() {
    setDraftVisibility("available")
    setDraftScopes(null)
    setDraftInstanceId("all")
    setPendingSort(null)
    setDraftServiceTabs(DEFAULT_SERVICE_TABS_PREFS)
  }

  const draftFilterCount =
    (draftVisibility !== "available" ? 1 : 0) +
    (draftScopes !== null ? 1 : 0) +
    (!props.hideServiceFilter && draftInstanceId !== "all" ? 1 : 0)

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogTrigger asChild>
        <Button variant="outline" size="sm">
          <FishingRodIcon data-icon="inline-start" />
          {t("filter")}
          {props.activeFilterCount > 0 ? (
            <Badge variant="secondary" className="h-5 min-w-5 px-1.5">
              {props.activeFilterCount}
            </Badge>
          ) : null}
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
                {props.onSort || props.onServiceTabsPrefsChange ? (
                  <TabsTrigger value="sort">{t("sortLabel")}</TabsTrigger>
                ) : null}
              </TabsList>

              <TabsContent
                value="filter"
                className="min-h-0 overflow-y-auto [scrollbar-width:none]"
              >
                <FieldGroup>
                  <div className="flex flex-col gap-6">
                    <fieldset className="min-w-0">
                      <legend className="mb-2 text-sm font-medium">{t("availability")}</legend>
                      <div className="grid grid-cols-2 gap-2">
                        {(["available", "removed"] as const).map((status) => (
                          <SketchCheckbox
                            key={status}
                            checked={draftVisibility === "all" || draftVisibility === status}
                            onCheckedChange={(checked) => {
                              const other = status === "available" ? "removed" : "available"
                              const hasOther =
                                draftVisibility === other || draftVisibility === "all"
                              setDraftVisibility(
                                checked ? (hasOther ? "all" : status) : hasOther ? other : "none",
                              )
                            }}
                          >
                            <span
                              className="truncate"
                              title={t(status === "available" ? "available" : "filterRemoved")}
                            >
                              {t(status === "available" ? "available" : "filterRemoved")}
                            </span>
                          </SketchCheckbox>
                        ))}
                      </div>
                    </fieldset>
                    <fieldset className="min-w-0 border-t pt-3">
                      <legend className="sr-only">{t("scope")}</legend>
                      <div className="grid grid-cols-1 gap-2 @min-[400px]:grid-cols-3">
                        <SketchCheckbox
                          checked={selected.length === scopeKeys.length}
                          onCheckedChange={(checked) => setDraftScopes(checked ? null : [])}
                        >
                          <span className="truncate" title={t("filterAll")}>
                            {t("filterAll")}
                          </span>
                        </SketchCheckbox>
                        {scopeOptions.map(({ key, label }) => (
                          <SketchCheckbox
                            key={key}
                            checked={selected.includes(key)}
                            onCheckedChange={(checked) => {
                              const next = checked
                                ? [...selected, key]
                                : selected.filter((item) => item !== key)
                              setDraftScopes(next.length === scopeKeys.length ? null : next)
                            }}
                          >
                            <span className="truncate" title={label}>
                              {label}
                            </span>
                          </SketchCheckbox>
                        ))}
                      </div>
                    </fieldset>
                    {props.hideServiceFilter ? null : (
                      <Field className="col-span-full">
                        <FieldLabel>{t("service")}</FieldLabel>
                        <Select value={draftInstanceId} onValueChange={setDraftInstanceId}>
                          <SelectTrigger className="w-full">
                            <SelectValue placeholder={t("service")} />
                          </SelectTrigger>
                          <SelectContent>
                            <SelectGroup>
                              <SelectItem value="all">{t("allServices")}</SelectItem>
                              {props.scopeInstances.map((service) => (
                                <SelectItem key={service.instance_id} value={service.instance_id}>
                                  {service.scope.type === "store"
                                    ? `${service.service_name} · ${t("store")}`
                                    : `${service.service_name} · ${t("agent")} ${service.scope.agent_id}`}
                                </SelectItem>
                              ))}
                            </SelectGroup>
                          </SelectContent>
                        </Select>
                      </Field>
                    )}
                  </div>
                  {props.onClearPolicy ? (
                    <Button variant="outline" className="w-full" onClick={props.onClearPolicy}>
                      {t("clearToolPolicy")}
                    </Button>
                  ) : null}
                </FieldGroup>
              </TabsContent>

              {props.onSort || props.onServiceTabsPrefsChange ? (
                <TabsContent
                  value="sort"
                  className="min-h-0 overflow-y-auto [scrollbar-width:none]"
                >
                  <div className="flex flex-col gap-6">
                    {props.onSort ? (
                      <fieldset className="min-w-0">
                        <legend className="mb-2 text-sm font-medium">{props.noun}</legend>
                        <div className="grid grid-cols-1 gap-2 @min-[400px]:grid-cols-2">
                          {(["name", "service"] as const).map((value) => (
                            <SketchCheckbox
                              key={value}
                              checked={pendingSort === value}
                              onCheckedChange={(checked) => setPendingSort(checked ? value : null)}
                            >
                              <span
                                className="truncate"
                                title={t(value === "name" ? "sortName" : "service")}
                              >
                                {t(value === "name" ? "sortName" : "service")}
                              </span>
                            </SketchCheckbox>
                          ))}
                        </div>
                      </fieldset>
                    ) : null}

                    {props.onServiceTabsPrefsChange ? (
                      <fieldset className="min-w-0 border-t pt-3">
                        <legend className="mb-2 text-sm font-medium">Tab</legend>
                        <div className="flex flex-wrap gap-2">
                          {(
                            [
                              ["name", "serviceTabsSortName"],
                              ["added_newest", "serviceTabsSortAddedNewest"],
                              ["added_oldest", "serviceTabsSortAddedOldest"],
                            ] as const
                          ).map(([value, labelKey]) => (
                            <SketchCheckbox
                              key={value}
                              className="w-auto"
                              checked={draftServiceTabs.sort === value}
                              onCheckedChange={(checked) => {
                                if (!checked) return
                                setDraftServiceTabs((current) => ({ ...current, sort: value }))
                              }}
                            >
                              <span title={t(labelKey)}>{t(labelKey)}</span>
                            </SketchCheckbox>
                          ))}
                        </div>
                      </fieldset>
                    ) : null}

                    {props.onServiceTabsPrefsChange ? (
                      <fieldset className="min-w-0 border-t pt-3">
                        <legend className="mb-2 text-sm font-medium">{t("serviceTabsMisc")}</legend>
                        <SketchCheckbox
                          checked={draftServiceTabs.showDisconnected}
                          onCheckedChange={(showDisconnected) =>
                            setDraftServiceTabs((current) => ({ ...current, showDisconnected }))
                          }
                        >
                          <span className="truncate" title={t("serviceTabsShowDisconnected")}>
                            {t("serviceTabsShowDisconnected")}
                          </span>
                        </SketchCheckbox>
                      </fieldset>
                    ) : null}
                  </div>
                </TabsContent>
              ) : null}
            </Tabs>
          </aside>
        </div>

        <div className="shrink-0 border-t px-5 py-3.5">
          <DialogFooter className={draftFilterCount > 0 ? "sm:justify-between" : "sm:justify-end"}>
            {draftFilterCount > 0 ? (
              <Button type="button" variant="ghost" onClick={resetDraft}>
                {t("reset")}
              </Button>
            ) : null}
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
