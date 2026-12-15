import { useState } from "react"
import { FishingRodIcon } from "lucide-react"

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
import { FieldGroup } from "@/components/ui/field"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

export type FrameSessionSortBy = "time" | "frames" | "request" | "response" | "service"

export function FramesFilterDialog(props: {
  activeFilterCount: number
  onScopeFilterChange: (value: string) => void
  onSort: (value: FrameSessionSortBy) => void
  scopeFilter: string
  scopes: string[]
  sortBy: FrameSessionSortBy | null
}) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [draftScope, setDraftScope] = useState(props.scopeFilter)
  const [pendingSort, setPendingSort] = useState<FrameSessionSortBy | null>(props.sortBy)

  function beginDraft() {
    setDraftScope(props.scopeFilter)
    setPendingSort(props.sortBy)
  }

  function onOpenChange(next: boolean) {
    if (next) beginDraft()
    setOpen(next)
  }

  function confirm() {
    props.onScopeFilterChange(draftScope)
    if (pendingSort) props.onSort(pendingSort)
    setOpen(false)
  }

  function resetDraft() {
    setDraftScope("all")
    setPendingSort(null)
  }

  const draftFilterCount = draftScope !== "all" ? 1 : 0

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
                <TabsTrigger value="sort">{t("sortLabel")}</TabsTrigger>
              </TabsList>

              <TabsContent
                value="filter"
                className="min-h-0 overflow-y-auto [scrollbar-width:none]"
              >
                <FieldGroup>
                  <fieldset className="min-w-0">
                    <legend className="mb-2 text-sm font-medium">{t("scope")}</legend>
                    <div className="flex flex-wrap gap-2">
                      <SketchCheckbox
                        className="w-auto"
                        checked={draftScope === "all"}
                        onCheckedChange={(checked) => {
                          if (checked) setDraftScope("all")
                        }}
                      >
                        <span title={t("filterAll")}>{t("filterAll")}</span>
                      </SketchCheckbox>
                      {props.scopes.map((scope) => (
                        <SketchCheckbox
                          key={scope}
                          className="w-auto"
                          checked={draftScope === scope}
                          onCheckedChange={(checked) => {
                            if (checked) setDraftScope(scope)
                          }}
                        >
                          <span title={scope === "store" ? t("store") : scope}>
                            {scope === "store" ? t("store") : scope}
                          </span>
                        </SketchCheckbox>
                      ))}
                    </div>
                  </fieldset>
                </FieldGroup>
              </TabsContent>

              <TabsContent value="sort" className="min-h-0 overflow-y-auto [scrollbar-width:none]">
                <div className="flex flex-col gap-6">
                  <fieldset className="min-w-0">
                    <legend className="mb-2 text-sm font-medium">{t("navTools")}</legend>
                    <div className="flex flex-wrap gap-2">
                      {(
                        [
                          ["time", "gatewayFramesColTime"],
                          ["frames", "gatewayFramesColCount"],
                          ["request", "gatewayFramesColRequest"],
                          ["response", "gatewayFramesColResponse"],
                          ["service", "service"],
                        ] as const
                      ).map(([value, labelKey]) => (
                        <SketchCheckbox
                          key={value}
                          className="w-auto"
                          checked={pendingSort === value}
                          onCheckedChange={(checked) => setPendingSort(checked ? value : null)}
                        >
                          <span title={t(labelKey)}>{t(labelKey)}</span>
                        </SketchCheckbox>
                      ))}
                    </div>
                  </fieldset>
                </div>
              </TabsContent>
            </Tabs>
          </aside>
        </div>

        <div className="shrink-0 border-t px-5 py-3.5">
          <DialogFooter className={draftFilterCount > 0 ? "sm:justify-between" : "sm:justify-end"}>
            {draftFilterCount > 0 || pendingSort !== null ? (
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
