import { FolderSymlinkIcon } from "lucide-react"

import { PanelCard } from "@/components/shared/panel-card"
import { Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from "@/components/ui/empty"
import { useI18n } from "@/lib/i18n-context"

/** Placeholder for the mcpfs workspace: published-directory surface lives here. */
export function McpfsView() {
  const { t } = useI18n()

  return (
    <>
      <WorkspaceHeader />
      <PanelCard className="min-h-0 flex-1">
        <Empty className="border-0">
          <EmptyHeader>
            <EmptyMedia variant="icon">
              <FolderSymlinkIcon />
            </EmptyMedia>
            <EmptyTitle>{t("mcpfsComingSoonTitle")}</EmptyTitle>
            <EmptyDescription>{t("mcpfsComingSoonDescription")}</EmptyDescription>
          </EmptyHeader>
        </Empty>
      </PanelCard>
    </>
  )
}

function WorkspaceHeader() {
  const { t } = useI18n()

  return (
    <div className="min-w-0 shrink-0 pl-4">
      <h1 className="text-lg font-semibold">{t("mcpfsWorkspaceTitle")}</h1>
      <p
        className="mt-1 truncate text-sm text-muted-foreground"
        title={t("mcpfsWorkspaceDescription")}
      >
        {t("mcpfsWorkspaceDescription")}
      </p>
    </div>
  )
}
