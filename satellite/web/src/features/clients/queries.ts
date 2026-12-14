import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query"

import {
  ensureGateway,
  getClientVersion,
  getGatewayProjection,
  getGatewayStatus,
  getWiredClients,
  listClients,
  unwireClient,
  wireClient,
  type ClientInventory,
  type ScopeRef,
} from "@/lib/api"
import { uninstallClientPlugin } from "@/lib/api/plugins"
import { getSelectedHost } from "@/lib/api/backend"
import { queryKeys } from "@/lib/query-keys"
import { toast } from "sonner"
import { useI18n } from "@/lib/i18n-context"

export function useClientsQuery(workspace?: string) {
  return useQuery({
    queryKey: workspace ? [...queryKeys.clients, workspace] : queryKeys.clients,
    queryFn: () => listClients(workspace),
  })
}

/** CLI semver probe; isolated from the clients list so listing stays fast. */
export function useClientVersionQuery(clientId: string, enabled: boolean) {
  return useQuery({
    queryKey: queryKeys.clientVersion(clientId),
    queryFn: () => getClientVersion(clientId),
    enabled,
    staleTime: 60_000,
    retry: false,
  })
}

export function useWiredClientsQuery() {
  return useQuery({ queryKey: queryKeys.wiredClients, queryFn: getWiredClients })
}

export function useGatewayStatusQuery() {
  return useQuery({
    queryKey: queryKeys.gatewayStatus,
    queryFn: getGatewayStatus,
    refetchInterval: (query) => (query.state.data?.starting ? 500 : 5_000),
  })
}

/**
 * Resolve into a ready gateway serving `scope`. Runs automatically on mount
 * (the mcpfs detail view cannot browse or refresh without it); the caller
 * renders the state from the mutation itself.
 */
export function useEnsureGatewayMutation() {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (scope: ScopeRef) => ensureGateway(scope),
    onSettled: () =>
      client.invalidateQueries({ queryKey: ["gateway", getSelectedHost(), "status"] }),
  })
}

/** Live projection issues; only polled while the gateway child is running. */
export function useGatewayProjectionQuery(running: boolean) {
  return useQuery({
    queryKey: queryKeys.gatewayProjection,
    queryFn: getGatewayProjection,
    enabled: running,
    refetchInterval: 5_000,
  })
}

export function useClientLifecycle() {
  const queryClient = useQueryClient()
  const { t } = useI18n()
  return useMutation({
    mutationFn: async ({
      client,
      action,
    }: {
      client: ClientInventory
      action: "activate" | "deactivate" | "delete"
    }) => {
      if (action === "activate") return wireClient(client.id)
      if (action === "deactivate") return unwireClient(client.id)
      return uninstallClientPlugin(client.id)
    },
    onSuccess: async (_, { client, action }) => {
      const message = {
        activate: "clientsWireOk",
        deactivate: "clientsUnwireOk",
        delete: "clientsDeleteOk",
      }[action]
      toast.success(t(message, { client: client.label }))
      await Promise.all(
        [
          queryKeys.clients,
          queryKeys.gatewayStatus,
          queryKeys.gatewayProjection,
          queryKeys.scopes,
          queryKeys.agents,
          queryKeys.agentConfig(client.id),
        ].map((queryKey) => queryClient.invalidateQueries({ queryKey })),
      )
    },
    onError: (error) => toast.error(error.message),
  })
}
