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
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

export function AgentsFilterDialog(props: {
  installedOnly: boolean
  onInstalledOnlyChange: (value: boolean) => void
}) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [draftInstalledOnly, setDraftInstalledOnly] = useState(props.installedOnly)
  const activeFilterCount = props.installedOnly ? 1 : 0

  function onOpenChange(next: boolean) {
    if (next) setDraftInstalledOnly(props.installedOnly)
    setOpen(next)
  }

  function confirm() {
    props.onInstalledOnlyChange(draftInstalledOnly)
    setOpen(false)
  }

  function resetDraft() {
    setDraftInstalledOnly(false)
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogTrigger asChild>
        <Button variant="outline" size="sm">
          <FishingRodIcon data-icon="inline-start" />
          {t("filter")}
          {activeFilterCount > 0 ? (
            <Badge variant="secondary" className="h-5 min-w-5 px-1.5">
              {activeFilterCount}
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
              </TabsList>

              <TabsContent
                value="filter"
                className="min-h-0 overflow-y-auto [scrollbar-width:none]"
              >
                <div className="flex flex-col gap-6">
                  <fieldset className="min-w-0">
                    <legend className="mb-2 text-sm font-medium">{t("pluginInstalled")}</legend>
                    <div className="flex flex-wrap gap-2">
                      <SketchCheckbox
                        className="w-auto"
                        checked={draftInstalledOnly}
                        onCheckedChange={setDraftInstalledOnly}
                      >
                        <span title={t("pluginFilterInstalledOnly")}>
                          {t("pluginFilterInstalledOnly")}
                        </span>
                      </SketchCheckbox>
                    </div>
                  </fieldset>
                </div>
              </TabsContent>
            </Tabs>
          </aside>
        </div>

        <div className="shrink-0 border-t px-5 py-3.5">
          <DialogFooter className={activeFilterCount > 0 ? "sm:justify-between" : "sm:justify-end"}>
            {activeFilterCount > 0 ? (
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
