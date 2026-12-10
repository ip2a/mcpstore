import { useState } from "react"
import { useIsMutating, useMutation, useQuery, useQueryClient } from "@tanstack/react-query"
import { toast } from "sonner"
import { appApi } from "@/lib/api/client"
import { DIALOG_SIZE, DIALOG_DETAIL_GRID, DIALOG_DETAIL_RAIL, DIALOG_DETAIL_ASIDE } from "@/components/shared/dialog-size"
import { JsonBlock } from "@/components/shared/json-block"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { Dialog, DialogContent, DialogHeader, DialogTitle, DialogDescription, DialogFooter } from "@/components/ui/dialog"
import { AlertDialog, AlertDialogContent, AlertDialogHeader, AlertDialogTitle, AlertDialogDescription, AlertDialogFooter, AlertDialogCancel, AlertDialogAction, AlertDialogTrigger } from "@/components/ui/alert-dialog"

import { McpfsPathBrowser } from "@/features/mcpfs/mcpfs-path-browser"
import { PanelCard } from "@/components/shared/panel-card"
import { breadcrumbUppercase, WorkspaceBreadcrumb } from "@/components/shared/workspace-page-header"
import { Tabs, TabsContent, TabsTrigger } from "@/components/ui/tabs"
import {
  WORKSPACE_LIST_INSET_CLASSNAME,
  WORKSPACE_PANEL_CLASSNAME,
  WORKSPACE_TABS_CLASSNAME,
  WORKSPACE_TOOLBAR_CLASSNAME,
} from "@/components/shared/workspace-toolbar"
import { WorkspaceTabsList } from "@/components/shared/workspace-tabs-list"
import { useI18n } from "@/lib/i18n-context"

/** Where the scope's default publish lands: ~/.mcpstore/mcpfs/<scope>. */
function mcpfsScopeRoot(scopeId: string): string {
  return `~/.mcpstore/mcpfs/${mcpfsScopeDirName(scopeId)}`
}

/** Default publish root for a scope: ~/.mcpstore/mcpfs/<scope>. */
export function mcpfsScopeDirName(scopeId: string): string {
  return scopeId === "store" ? "store" : `agent-${scopeId}`
}

/**
 * One scope's published directory, browsed inside the snapshot: the scope is
 * the root, every entry below is what the last publish or refresh wrote.
 * Files are shown as entries; none of them runs. The surface preview lands
 * here later as another tab.
 */
export function McpfsScopeDetailView({
  scopeId,
  onOpenScope,
}: {
  scopeId: string
  onOpenScope?: () => void
}) {
  const { t } = useI18n()
  const scopeTitle = scopeId === "store" ? t("store") : scopeId

  return (
    <>
      <WorkspaceBreadcrumb
        ariaLabel={t("mcpfs")}
        subtitle={t("mcpfsScopeDescription")}
        crumbs={[
          { label: breadcrumbUppercase(t("navAgents")), onClick: onOpenScope },
          { label: breadcrumbUppercase(scopeTitle), onClick: onOpenScope },
          { label: t("mcpfs") },
        ]}
      />

      <PanelCard className={WORKSPACE_PANEL_CLASSNAME}>
        <Tabs defaultValue="path" className={WORKSPACE_TABS_CLASSNAME}>
          <div className={WORKSPACE_TOOLBAR_CLASSNAME}>
            <WorkspaceTabsList value="path">
              <TabsTrigger value="path" className="flex-none">
                {t("mcpfsPathTab")}
              </TabsTrigger>
            </WorkspaceTabsList>
          </div>
          <TabsContent
            value="path"
            className={`mt-0 flex min-h-0 flex-1 flex-col overflow-hidden ${WORKSPACE_LIST_INSET_CLASSNAME}`}
          >
            <ScopePublication key={scopeId} scopeId={scopeId} detail />
          </TabsContent>
        </Tabs>
      </PanelCard>
    </>
  )
}

/** The mcpfs-section row: where this scope publishes to, with a drill-in affordance. */
export function McpfsScopeEntryRow({ scopeId, onOpen }: { scopeId: string; onOpen: () => void }) {
  const { t } = useI18n()

  return (
    <button
      type="button"
      className="flex w-full items-center justify-between gap-4 px-4 py-3.5 text-left transition-colors hover:bg-muted/40"
      onClick={onOpen}
    >
      <div className="flex min-w-0 flex-1 items-center gap-3">
        <div className="min-w-0 flex-1 space-y-0.5">
          <div className="text-sm leading-snug font-medium">{t("mcpfsScopeRow")}</div>
          <p className="truncate font-mono text-xs leading-normal text-muted-foreground">
            {mcpfsScopeRoot(scopeId)}
          </p>
        </div>
      </div>
      <ChevronRightIcon className="size-4 shrink-0 text-muted-foreground" />
    </button>
  )
}
