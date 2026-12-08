import { useState } from "react"
import { FishingRodIcon } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog"
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Label } from "@/components/ui/label"
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group"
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
  type ServiceTabSort,
  type ServiceTabsPrefs,
} from "@/features/mcp-registry/service-tabs-prefs"
import { Switch } from "@/components/ui/switch"
import { useI18n } from "@/lib/i18n-context"
import type { ScopeView, ServiceInstance, ToolVisibilityFilter } from "@/lib/api"
import { cn } from "@/lib/utils"

export type ToolSortBy = "name" | "service"

function scopeSelectValue(scope: ScopeView): "all" | "store" | "agent" {
  return scope.type
}

function scopeFromDraft(
  draft: "all" | "store" | "agent",
  agentId: string,
  fallbackAgentId: string,
): ScopeView {
  if (draft === "all") return { type: "all" }
  if (draft === "store") return { type: "store" }
  return { type: "agent", agent_id: agentId || fallbackAgentId }
}

export function ToolsFilterDialog(props: {
  activeFilterCount: number
  agentId: string
  agentIds: string[]
  hideServiceFilter?: boolean
  instanceId: string
  onClearPolicy?: () => void
  onInstanceIdChange: (value: string) => void
  onServiceTabsPrefsChange?: (value: ServiceTabsPrefs) => void
  onSort?: (value: ToolSortBy) => void
  onSelectedScopeChange: (value: ScopeView) => void
  onVisibilityFilterChange: (value: ToolVisibilityFilter) => void
  selectedScope: ScopeView
  scopeInstances: ServiceInstance[]
  serviceTabsPrefs?: ServiceTabsPrefs
  sortBy?: ToolSortBy | null
  visibilityFilter: ToolVisibilityFilter
}) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [draftVisibility, setDraftVisibility] = useState(props.visibilityFilter)
  const [draftScopeKind, setDraftScopeKind] = useState(scopeSelectValue(props.selectedScope))
  const [draftAgentId, setDraftAgentId] = useState(props.agentId)
  const [draftInstanceId, setDraftInstanceId] = useState(props.instanceId)
  const [pendingSort, setPendingSort] = useState<ToolSortBy | null>(null)
  const [draftServiceTabs, setDraftServiceTabs] = useState(
    props.serviceTabsPrefs ?? DEFAULT_SERVICE_TABS_PREFS,
  )

  function beginDraft() {
    setDraftVisibility(props.visibilityFilter)
    setDraftScopeKind(scopeSelectValue(props.selectedScope))
    setDraftAgentId(props.agentId)
    setDraftInstanceId(props.instanceId)
    setPendingSort(props.sortBy ?? null)
    setDraftServiceTabs(props.serviceTabsPrefs ?? DEFAULT_SERVICE_TABS_PREFS)
  }

  function onOpenChange(next: boolean) {
    if (next) beginDraft()
    setOpen(next)
  }

  function confirm() {
    const nextAgentId =
      draftScopeKind === "agent" ? draftAgentId || props.agentIds[0] || "" : draftAgentId
    const nextScope =
      draftScopeKind === "agent" && !nextAgentId
        ? ({ type: "all" } as ScopeView)
        : scopeFromDraft(draftScopeKind, nextAgentId, props.agentIds[0] || "")
    props.onVisibilityFilterChange(draftVisibility)
    props.onSelectedScopeChange(nextScope)
    if (!props.hideServiceFilter) props.onInstanceIdChange(draftInstanceId)
    if (pendingSort) props.onSort?.(pendingSort)
    props.onServiceTabsPrefsChange?.(draftServiceTabs)
    setOpen(false)
  }

  function resetDraft() {
    setDraftVisibility("available")
    setDraftScopeKind("all")
    setDraftAgentId("")
    setDraftInstanceId("all")
    setPendingSort(null)
    setDraftServiceTabs(DEFAULT_SERVICE_TABS_PREFS)
  }

  const draftFilterCount =
    (draftVisibility !== "available" ? 1 : 0) +
    (draftScopeKind !== "all" ? 1 : 0) +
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
          "h-[54.4dvh] w-[min(90vw,calc(54.4dvh*1.618))]",
        )}
      >
        <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[640px]:px-5">
          <DialogTitle>{t("filter")}</DialogTitle>
          <DialogDescription>{t("toolFilterDescription")}</DialogDescription>
        </DialogHeader>

        <div className="grid min-h-0 flex-1 grid-cols-1 grid-rows-[minmax(0,1fr)_auto] gap-4 overflow-hidden px-4 py-4 @min-[640px]:grid-cols-[auto_minmax(0,1fr)] @min-[640px]:grid-rows-1 @min-[640px]:gap-5 @min-[640px]:px-5 @min-[640px]:py-4">
          <FieldGroup className="min-h-0 overflow-y-auto [scrollbar-width:none]">
            <div className="grid grid-cols-1 gap-4 @min-[400px]:grid-cols-2">
              <Field>
                <FieldLabel>{t("availability")}</FieldLabel>
                <Select
                  value={draftVisibility}
                  onValueChange={(value) => setDraftVisibility(value as ToolVisibilityFilter)}
                >
                  <SelectTrigger className="w-full">
                    <SelectValue placeholder={t("availability")} />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectGroup>
                      <SelectItem value="available">{t("available")}</SelectItem>
                      <SelectItem value="removed">{t("filterRemoved")}</SelectItem>
                      <SelectItem value="all">{t("filterAll")}</SelectItem>
                    </SelectGroup>
                  </SelectContent>
                </Select>
              </Field>
              <Field>
                <FieldLabel>{t("scope")}</FieldLabel>
                <Select
                  value={draftScopeKind}
                  onValueChange={(value) => {
                    const next = value as "all" | "store" | "agent"
                    setDraftScopeKind(next)
                    if (next !== "agent") setDraftAgentId("")
                  }}
                >
                  <SelectTrigger className="w-full">
                    <SelectValue placeholder={t("scope")} />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectGroup>
                      <SelectItem value="all">{t("filterAll")}</SelectItem>
                      <SelectItem value="store">{t("store")}</SelectItem>
                      <SelectItem value="agent">{t("agent")}</SelectItem>
                    </SelectGroup>
                  </SelectContent>
                </Select>
              </Field>
              <Field>
                <FieldLabel>{t("agent")}</FieldLabel>
                <Select
                  value={draftAgentId || "none"}
                  onValueChange={(value) => setDraftAgentId(value === "none" ? "" : value)}
                  disabled={draftScopeKind !== "agent"}
                >
                  <SelectTrigger className="w-full">
                    <SelectValue placeholder={t("agent")} />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectGroup>
                      <SelectItem value="none">{t("noAgent")}</SelectItem>
                      {props.agentIds.map((id) => (
                        <SelectItem key={id} value={id}>
                          {id}
                        </SelectItem>
                      ))}
                    </SelectGroup>
                  </SelectContent>
                </Select>
              </Field>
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

          <aside className="flex h-full min-h-0 min-w-0 w-full flex-col max-h-[min(40dvh,20rem)] gap-4 overflow-y-auto [scrollbar-width:none] @min-[640px]:h-full @min-[640px]:max-h-none">
            {props.onServiceTabsPrefsChange ? (
              <div className="flex shrink-0 flex-col gap-3">
                <FieldLabel className="shrink-0">{t("serviceTabsPrefsLabel")}</FieldLabel>
                <RadioGroup
                  value={draftServiceTabs.sort}
                  onValueChange={(value) =>
                    setDraftServiceTabs((current) => ({
                      ...current,
                      sort: value as ServiceTabSort,
                    }))
                  }
                  className="flex flex-col gap-3"
                >
                  <Field orientation="horizontal" className="items-center gap-2">
                    <RadioGroupItem value="name" id="tool-service-tab-sort-name" />
                    <Label htmlFor="tool-service-tab-sort-name" className="font-normal">
                      {t("serviceTabsSortName")}
                    </Label>
                  </Field>
                  <Field orientation="horizontal" className="items-center gap-2">
                    <RadioGroupItem value="added_newest" id="tool-service-tab-sort-newest" />
                    <Label htmlFor="tool-service-tab-sort-newest" className="font-normal">
                      {t("serviceTabsSortAddedNewest")}
                    </Label>
                  </Field>
                  <Field orientation="horizontal" className="items-center gap-2">
                    <RadioGroupItem value="added_oldest" id="tool-service-tab-sort-oldest" />
                    <Label htmlFor="tool-service-tab-sort-oldest" className="font-normal">
                      {t("serviceTabsSortAddedOldest")}
                    </Label>
                  </Field>
                </RadioGroup>
                <Field orientation="horizontal" className="items-center justify-between gap-2">
                  <Label htmlFor="tool-service-tab-show-disconnected" className="font-normal">
                    {t("serviceTabsShowDisconnected")}
                  </Label>
                  <Switch
                    id="tool-service-tab-show-disconnected"
                    checked={draftServiceTabs.showDisconnected}
                    onCheckedChange={(showDisconnected) =>
                      setDraftServiceTabs((current) => ({ ...current, showDisconnected }))
                    }
                  />
                </Field>
              </div>
            ) : null}
            {props.onSort ? (
              <div className="flex min-h-0 flex-1 flex-col gap-3">
                <FieldLabel className="shrink-0">{t("sortLabel")}</FieldLabel>
                <p className="text-sm text-muted-foreground">{t("sortHint")}</p>
                <RadioGroup
                  value={pendingSort ?? undefined}
                  onValueChange={(value) => setPendingSort(value as ToolSortBy)}
                  className="flex flex-col gap-3"
                >
                  <Field orientation="horizontal" className="items-center gap-2">
                    <RadioGroupItem value="name" id="tool-sort-name" />
                    <Label htmlFor="tool-sort-name" className="font-normal">
                      {t("sortName")}
                    </Label>
                  </Field>
                  <Field orientation="horizontal" className="items-center gap-2">
                    <RadioGroupItem value="service" id="tool-sort-service" />
                    <Label htmlFor="tool-sort-service" className="font-normal">
                      {t("service")}
                    </Label>
                  </Field>
                </RadioGroup>
              </div>
            ) : props.onServiceTabsPrefsChange ? null : (
              <div className="text-sm text-muted-foreground">{t("toolFilterDescription")}</div>
            )}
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
