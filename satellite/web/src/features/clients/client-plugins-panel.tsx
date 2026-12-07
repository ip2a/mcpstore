import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query"
import { toast } from "sonner"

import { ApiError } from "@/lib/api"
import { FluidCardGrid } from "@/components/shared/fluid-card-grid"
import { ScrollPane } from "@/components/shared/scroll-pane"
import { PluginListCard } from "@/components/shared/plugin-list-card"
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert"
import { TriangleAlertIcon } from "lucide-react"
import {
  detectMarketClients,
  disableClientPlugin,
  enableClientPlugin,
  installClientPlugin,
  listClientPlugins,
  listMarketPlugins,
  refreshMarketCatalog,
  uninstallClientPlugin,
  updateClientPlugin,
} from "@/lib/api/plugins"
import { useI18n } from "@/lib/i18n-context"
import { queryKeys } from "@/lib/query-keys"

/** The market-unreachable failure code is deliberately separate from generic internal errors. */
export function isMarketUnreachableError(error: unknown): boolean {
  return error instanceof ApiError && error.code === "market_unreachable"
}

function usePluginRefresh() {
  const queryClient = useQueryClient()
  return () => {
    void queryClient.invalidateQueries({ queryKey: queryKeys.clientPlugins })
    void queryClient.invalidateQueries({ queryKey: queryKeys.clientPluginMarket })
    void queryClient.invalidateQueries({ queryKey: queryKeys.clients })
  }
}

/** Install/uninstall/enable/disable with toast + cache refresh. */
export function usePluginAction() {
  const { t } = useI18n()
  const refresh = usePluginRefresh()
  return useMutation({
    mutationFn: async ({
      action,
      id,
    }: {
      action: "install" | "uninstall" | "enable" | "disable"
      id: string
    }) => {
      if (action === "install") {
        await installClientPlugin(id)
        // Market install leaves the plugin disabled; enable so it appears in the clients list.
        await enableClientPlugin(id)
        return
      }
      if (action === "uninstall") return uninstallClientPlugin(id)
      if (action === "enable") return enableClientPlugin(id)
      return disableClientPlugin(id)
    },
    onSuccess: () => {
      toast.success(t("clientPluginActionDone"))
      refresh()
    },
    onError: (error) => {
      toast.error(error instanceof Error ? error.message : String(error))
    },
  })
}

/** Real update: verified in-place replacement by the daemon; enablement is kept, never uninstalled. */
export function usePluginUpdate() {
  const { t } = useI18n()
  const refresh = usePluginRefresh()
  return useMutation({
    mutationFn: (id: string) => updateClientPlugin(id),
    onSuccess: () => {
      toast.success(t("clientPluginActionDone"))
      refresh()
    },
    onError: (error) => {
      toast.error(error instanceof Error ? error.message : String(error))
    },
  })
}

/** Fetch, validate, and cache the catalog from the configured market source. */
export function usePluginCatalogRefresh() {
  const queryClient = useQueryClient()
  const { t } = useI18n()
  return useMutation({
    mutationFn: refreshMarketCatalog,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.clientPlugins })
      void queryClient.invalidateQueries({ queryKey: queryKeys.clientPluginMarket })
    },
    onError: (error) => {
      if (isMarketUnreachableError(error)) {
        toast.warning(t("clientPluginMarketUnreachable"), {
          description: t("clientPluginMarketUnreachableHint"),
        })
        return
      }
      toast.error(error instanceof Error ? error.message : String(error))
    },
  })
}

export function useClientPluginsQuery() {
  return useQuery({
    queryKey: queryKeys.clientPlugins,
    queryFn: listClientPlugins,
  })
}

export function useClientPluginMarketQuery() {
  return useQuery({
    queryKey: queryKeys.clientPluginMarket,
    queryFn: listMarketPlugins,
  })
}

export function useDetectMarketClients() {
  const { t } = useI18n()
  const queryClient = useQueryClient()
  return useMutation({
    mutationFn: detectMarketClients,
    onSuccess: ({ detected }) => {
      toast.success(t("clientPluginDetectDone", { count: detected.length }))
      void queryClient.invalidateQueries({ queryKey: queryKeys.clientPlugins })
      void queryClient.invalidateQueries({ queryKey: queryKeys.clientPluginMarket })
    },
    onError: (error) => {
      toast.error(error instanceof Error ? error.message : String(error))
    },
  })
}

/** Plugin market panel for the Clients → Market tab (card grid). */
export function ClientPluginMarketPanel({
  busy,
  onInstall,
  onUpdate,
}: {
  busy: boolean
  onInstall: (id: string) => void
  onUpdate: (id: string) => void
}) {
  const { t } = useI18n()
  const market = useClientPluginMarketQuery()
  const marketPlugins = market.data?.plugins ?? []

  if (market.isError) {
    if (isMarketUnreachableError(market.error)) {
      return (
        <div className="px-4 py-2">
          <Alert className="border-amber-500/40 bg-amber-500/10 text-amber-700 dark:text-amber-400">
            <TriangleAlertIcon />
            <AlertTitle>{t("clientPluginMarketUnreachable")}</AlertTitle>
            <AlertDescription>{t("clientPluginMarketUnreachableHint")}</AlertDescription>
          </Alert>
        </div>
      )
    }
    return (
      <div className="px-4 py-2">
        <p className="text-sm text-destructive">
          {market.error instanceof Error ? market.error.message : String(market.error)}
        </p>
      </div>
    )
  }

  if (marketPlugins.length === 0) {
    return (
      <div className="px-4 py-2">
        <p className="text-sm text-muted-foreground">{t("clientPluginMarketEmpty")}</p>
      </div>
    )
  }

  return (
    <ScrollPane className="min-h-0 flex-1" innerClassName="px-4 py-2">
      <FluidCardGrid>
        {marketPlugins.map((entry) => (
          <PluginListCard
            key={entry.id}
            busy={busy}
            plugin={{
              id: entry.id,
              name: entry.id,
              title: entry.label,
              description: entry.description?.trim() || "",
              version: entry.plugin_version,
              author: "mcpstore",
              installed: Boolean(entry.installed),
              kind: "agent",
              updateAvailable: entry.update_available,
              detect: entry.detect,
              icon: entry.icon,
              iconUrl: entry.icon_url,
            }}
            onInstall={onInstall}
            onUpdate={onUpdate}
          />
        ))}
      </FluidCardGrid>
    </ScrollPane>
  )
}
