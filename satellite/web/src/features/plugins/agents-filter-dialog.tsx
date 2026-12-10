import { useState } from "react"
import { FishingRodIcon } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { DIALOG_COMPACT_SIZE } from "@/components/shared/dialog-size"
import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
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
import { Field, FieldLabel } from "@/components/ui/field"
import { Label } from "@/components/ui/label"
import { useI18n } from "@/lib/i18n-context"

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
      <DialogContent className={DIALOG_COMPACT_SIZE}>
        <DialogHeader>
          <DialogTitle>{t("filter")}</DialogTitle>
          <DialogDescription>{t("pluginAgentsFilterDescription")}</DialogDescription>
        </DialogHeader>
        <Field className="gap-3">
          <FieldLabel>{t("pluginInstalled")}</FieldLabel>
          <Label className="flex items-center gap-2 text-sm font-normal">
            <Checkbox
              checked={draftInstalledOnly}
              onCheckedChange={(checked) => setDraftInstalledOnly(checked === true)}
            />
            {t("pluginFilterInstalledOnly")}
          </Label>
        </Field>
        <DialogFooter className={draftInstalledOnly ? "sm:justify-between" : "sm:justify-end"}>
          {draftInstalledOnly ? (
            <Button type="button" variant="ghost" onClick={resetDraft}>
              {t("reset")}
            </Button>
          ) : null}
          <div className="flex gap-2">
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
      </DialogContent>
    </Dialog>
  )
}
