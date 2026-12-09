import { useEffect, useState, type ReactNode } from "react"
import { PencilIcon } from "lucide-react"

import { Button } from "@/components/ui/button"
import { DIALOG_SIZE } from "@/components/shared/dialog-size"
import {
  Dialog,
  DialogClose,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Textarea } from "@/components/ui/textarea"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

export type InlineRouteSaveExtras = {
  /** Gateway visibility: false hides this tool from the catalog. */
  enabled?: boolean
}

type Props = {
  value: string
  /** Upstream / pre-override value shown on the left. Falls back to `value`. */
  originalValue?: string
  overridden: boolean
  label: string
  multiline?: boolean
  disabled?: boolean
  busy?: boolean
  className?: string
  textClassName?: string
  /**
   * When set, show a "disable this tool" switch under the original value.
   * Saved together with the text field on confirm.
   */
  enabledValue?: boolean
  /** Label for the enable/disable switch; defaults to the tool wording. */
  enabledSwitchLabel?: string
  /** Text for an empty original value; defaults to the description wording. */
  emptyOriginalText?: string
  /** Return `false` to keep the dialog open (e.g. validation failed). */
  onSave: (next: string, extras?: InlineRouteSaveExtras) => Promise<boolean | void> | boolean | void
  children?: ReactNode
}

const FILTER_DIALOG_SIZE = DIALOG_SIZE

/** Hover-reveal pencil → dialog edit. Overridden values render green. */
export function InlineRouteField({
  value,
  originalValue,
  overridden,
  label,
  multiline = false,
  disabled = false,
  busy = false,
  className,
  textClassName,
  enabledValue,
  enabledSwitchLabel,
  emptyOriginalText,
  onSave,
  children,
}: Props) {
  const { t } = useI18n()
  const [open, setOpen] = useState(false)
  const [draft, setDraft] = useState(value)
  const [draftEnabled, setDraftEnabled] = useState(true)
  const [saving, setSaving] = useState(false)
  const baseline = originalValue ?? value
  const showEnabledSwitch = enabledValue !== undefined

  useEffect(() => {
    if (!open) return
    setDraft(value)
    if (enabledValue !== undefined) setDraftEnabled(enabledValue)
  }, [open, value, enabledValue])

  async function submit() {
    const enabledChanged = showEnabledSwitch && draftEnabled !== enabledValue
    if (draft === value && !enabledChanged) {
      setOpen(false)
      return
    }
    setSaving(true)
    try {
      const ok = await onSave(draft, showEnabledSwitch ? { enabled: draftEnabled } : undefined)
      if (ok === false) return
      setOpen(false)
    } finally {
      setSaving(false)
    }
  }

  const display = children ?? value
  const editable = !disabled
  const originalText = baseline.trim() || emptyOriginalText || t("noDescription")

  return (
    <>
      <span className={cn("group/inline-route max-w-full", className)}>
        <span
          className={cn(
            "min-w-0 break-words",
            textClassName,
            overridden && "text-emerald-600 dark:text-emerald-400",
          )}
        >
          {display}
          {editable ? (
            <Button
              type="button"
              variant="ghost"
              size="icon-xs"
              className="ms-1 inline-flex align-text-bottom bg-transparent hover:bg-transparent dark:hover:bg-transparent opacity-0 transition-opacity group-hover/inline-route:opacity-100 focus-visible:opacity-100"
              aria-label={t("edit")}
              title={t("edit")}
              disabled={busy || saving}
              onClick={() => setOpen(true)}
            >
              <PencilIcon />
            </Button>
          ) : null}
        </span>
      </span>

      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent className={FILTER_DIALOG_SIZE}>
          <DialogHeader className="shrink-0 border-b px-4 py-4 @min-[560px]:px-5">
            <DialogTitle>{label}</DialogTitle>
          </DialogHeader>

          <div className="grid min-h-0 flex-1 grid-cols-1 gap-4 overflow-hidden px-4 py-4 @min-[560px]:grid-cols-2 @min-[560px]:gap-5 @min-[560px]:px-5">
            <div
              className={cn(
                "flex min-w-0 flex-col gap-2",
                multiline ? "min-h-0 overflow-hidden" : "",
              )}
            >
              <Label className="shrink-0 text-muted-foreground">{t("routeOriginalValue")}</Label>
              <div
                className={cn(
                  "overflow-auto rounded-md border bg-muted/30 px-3",
                  multiline ? "min-h-0 flex-1 py-2" : "flex h-9 items-center py-1",
                )}
              >
                <p
                  className={cn(
                    "break-words text-sm text-muted-foreground",
                    multiline ? "whitespace-pre-wrap" : "truncate font-mono",
                    !baseline.trim() && "italic",
                  )}
                >
                  {originalText}
                </p>
              </div>
              {showEnabledSwitch ? (
                <div className="flex items-center justify-between gap-3 pt-1">
                  <Label htmlFor="inline-route-disable" className="text-sm font-normal">
                    {enabledSwitchLabel ?? t("routeDisableTool")}
                  </Label>
                  <Switch
                    id="inline-route-disable"
                    checked={!draftEnabled}
                    disabled={saving || busy}
                    onCheckedChange={(disabledTool) => setDraftEnabled(!disabledTool)}
                  />
                </div>
              ) : null}
            </div>

            <div
              className={cn(
                "flex min-w-0 flex-col gap-2",
                multiline ? "min-h-0 overflow-hidden" : "",
              )}
            >
              <Label htmlFor="inline-route-draft" className="shrink-0">
                {t("routeNewValue")}
              </Label>
              {multiline ? (
                <Textarea
                  id="inline-route-draft"
                  value={draft}
                  onChange={(event) => setDraft(event.target.value)}
                  className="min-h-0 flex-1 resize-none"
                  autoFocus
                />
              ) : (
                <Input
                  id="inline-route-draft"
                  value={draft}
                  onChange={(event) => setDraft(event.target.value)}
                  className="font-mono"
                  autoFocus
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      event.preventDefault()
                      void submit()
                    }
                  }}
                />
              )}
            </div>
          </div>

          <div className="shrink-0 border-t px-5 py-3.5">
            <DialogFooter className="sm:justify-end">
              <DialogClose asChild>
                <Button type="button" variant="outline" disabled={saving}>
                  {t("cancel")}
                </Button>
              </DialogClose>
              <Button type="button" onClick={() => void submit()} disabled={saving || busy}>
                {saving ? t("saving") : t("save")}
              </Button>
            </DialogFooter>
          </div>
        </DialogContent>
      </Dialog>
    </>
  )
}
