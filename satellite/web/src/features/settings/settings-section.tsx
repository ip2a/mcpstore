import type { ReactNode } from "react"
import { ChevronRightIcon, PlusIcon } from "lucide-react"

import { cn } from "@/lib/utils"

/** Section title above a bordered card of setting rows (Cursor-style prefs). */
export function SettingsSection({
  title,
  description,
  titleAction,
  children,
  className,
}: {
  title?: string
  description?: string
  /** Shown after the title on hover / keyboard focus (e.g. remove project). */
  titleAction?: ReactNode
  children: ReactNode
  className?: string
}) {
  return (
    <div className={cn("flex flex-col gap-2", className)}>
      {title || description || titleAction ? (
        <div className="group/section-title flex items-center gap-2 px-0.5">
          <div className="min-w-0 flex-1">
            {title ? <h3 className="text-sm font-medium text-foreground">{title}</h3> : null}
            {description ? (
              <p className="mt-0.5 text-xs text-muted-foreground">{description}</p>
            ) : null}
          </div>
          {titleAction ? (
            <div className="shrink-0 opacity-0 transition-opacity group-hover/section-title:opacity-100 focus-within:opacity-100">
              {titleAction}
            </div>
          ) : null}
        </div>
      ) : null}
      <div className="divide-y divide-border/60 overflow-hidden rounded-xl border border-border/60 bg-card">
        {children}
      </div>
    </div>
  )
}

/** Title + description block shared by the settings row variants. */
function SettingsRowText({ title, description }: { title: string; description?: ReactNode }) {
  return (
    <div className="min-w-0 flex-1 space-y-0.5">
      <div className="text-sm leading-snug font-medium">{title}</div>
      {description ? (
        typeof description === "string" ? (
          <p className="text-xs leading-normal text-muted-foreground">{description}</p>
        ) : (
          <div className="text-xs leading-normal text-muted-foreground">{description}</div>
        )
      ) : null}
    </div>
  )
}

/** One settings row: title + description on the left, optional control on the right. */
export function SettingsRow({
  title,
  description,
  children,
  className,
}: {
  title: string
  description?: ReactNode
  children?: ReactNode
  className?: string
}) {
  return (
    <div className={cn("flex items-center justify-between gap-4 px-4 py-3.5", className)}>
      <SettingsRowText title={title} description={description} />
      {children != null ? <div className="flex shrink-0 items-center">{children}</div> : null}
    </div>
  )
}

/** Settings row that opens something on click — the whole row is the target. */
export function SettingsActionRow({
  title,
  description,
  onClick,
  className,
}: {
  title: string
  description?: ReactNode
  onClick: () => void
  className?: string
}) {
  return (
    <button
      type="button"
      className={cn(
        "flex w-full cursor-pointer items-center justify-between gap-4 px-4 py-3.5 text-left transition-colors hover:bg-muted/40",
        "outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50",
        className,
      )}
      onClick={onClick}
    >
      <SettingsRowText title={title} description={description} />
      <ChevronRightIcon className="size-4 shrink-0 text-muted-foreground" aria-hidden />
    </button>
  )
}

/** Title outside the frame plus a borderless key→value grid inside one bordered card. */
export function InfoPanel({
  title,
  children,
  className,
}: {
  title?: string
  children: ReactNode
  className?: string
}) {
  return (
    <div className={cn("flex flex-col gap-3", className)}>
      {title ? <h3 className="px-0.5 text-base font-semibold">{title}</h3> : null}
      <dl className="grid gap-y-2.5 rounded-xl border border-border/60 bg-card px-5 py-4">
        {children}
      </dl>
    </div>
  )
}

/** One key→value row for `InfoPanel`: muted label on the left, value on the right. */
export function InfoRow({
  label,
  children,
  className,
}: {
  label: string
  children: ReactNode
  className?: string
}) {
  return (
    <div
      className={cn(
        "grid grid-cols-[min(38%,10rem)_minmax(0,1fr)] items-baseline gap-4",
        className,
      )}
    >
      <dt className="text-sm text-muted-foreground">{label}</dt>
      <dd className="min-w-0 text-sm leading-normal [overflow-wrap:anywhere]">{children}</dd>
    </div>
  )
}

/** Footer row on a settings card. Same height as the clients "show remaining" row. */
export function SettingsCardAddRow({
  label = "Add",
  onClick,
}: {
  label?: string
  onClick?: () => void
}) {
  return (
    <button
      type="button"
      className="flex w-full items-center justify-center gap-1 px-4 py-3 text-sm text-muted-foreground transition-colors hover:bg-muted/40 hover:text-foreground"
      aria-label={label}
      onClick={onClick}
    >
      <PlusIcon className="size-4" />
    </button>
  )
}
