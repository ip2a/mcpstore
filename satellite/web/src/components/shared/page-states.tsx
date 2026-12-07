import { RefreshCwIcon, SaladIcon, ServerOffIcon } from "lucide-react"

import { Button } from "@/components/ui/button"
import {
  Empty,
  EmptyContent,
  EmptyDescription,
  EmptyHeader,
  EmptyMedia,
  EmptyTitle,
} from "@/components/ui/empty"
import { Skeleton } from "@/components/ui/skeleton"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

/** Fill the card / tab pane so Empty / Error / Skeleton can sit in the visual center. */
export const PAGE_STATE_FILL_CLASSNAME = "flex min-h-0 w-full flex-1 flex-col"

export function PageSkeleton({ className }: { className?: string }) {
  return (
    <div className={cn(PAGE_STATE_FILL_CLASSNAME, "justify-center gap-4 px-4 py-8", className)}>
      <div className="mx-auto flex w-full max-w-md flex-col gap-3">
        <Skeleton className="mx-auto h-8 w-40" />
        <Skeleton className="h-24 w-full" />
        <Skeleton className="h-36 w-full" />
      </div>
    </div>
  )
}

export function PageEmpty({
  className,
  title,
  titleClassName,
  description,
  onRefresh,
}: {
  className?: string
  title: string
  titleClassName?: string
  description?: string
  onRefresh?: () => void
}) {
  const { t } = useI18n()

  return (
    <Empty className={cn("min-h-0 flex-1 border-0 bg-transparent", className)}>
      <EmptyHeader>
        <EmptyMedia variant="icon" className="bg-transparent">
          <SaladIcon />
        </EmptyMedia>
        <EmptyTitle className={titleClassName}>{title}</EmptyTitle>
        {description ? <EmptyDescription>{description}</EmptyDescription> : null}
      </EmptyHeader>
      {onRefresh ? (
        <EmptyContent>
          <Button variant="outline" size="sm" onClick={onRefresh}>
            <RefreshCwIcon data-icon="inline-start" />
            {t("refresh")}
          </Button>
        </EmptyContent>
      ) : null}
    </Empty>
  )
}

export function PageError({
  className,
  title,
  message,
  onRefresh,
}: {
  className?: string
  title?: string
  message?: string
  onRefresh?: () => void
}) {
  const { t } = useI18n()

  return (
    <Empty role="alert" className={cn("min-h-0 flex-1 border-0 bg-transparent", className)}>
      <EmptyHeader>
        <EmptyMedia variant="icon">
          <ServerOffIcon />
        </EmptyMedia>
        <EmptyTitle>{title ?? t("pageErrorTitle")}</EmptyTitle>
        <EmptyDescription className="max-w-sm break-words">
          {message ?? t("pageErrorHint")}
        </EmptyDescription>
      </EmptyHeader>
      {onRefresh ? (
        <EmptyContent>
          <Button variant="outline" size="sm" onClick={onRefresh}>
            <RefreshCwIcon data-icon="inline-start" />
            {t("refresh")}
          </Button>
        </EmptyContent>
      ) : null}
    </Empty>
  )
}
