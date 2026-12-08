import { useQuery, useQueries } from "@tanstack/react-query"

import {
  listInstanceResources,
  listScopeResources,
  type ScopeView,
  type ServiceInstance,
} from "@/lib/api"
import { queryKeys } from "@/lib/query-keys"

/** Per-instance resources query — detail views only; the catalog page uses the scope aggregate. */
export function useInstanceResourcesQueries(instances: ServiceInstance[]) {
  return useQueries({
    queries: instances.map((instance) => ({
      queryKey: queryKeys.instanceResources(instance),
      queryFn: () => listInstanceResources(instance),
      // Listing no longer auto-connects (backend); default retry is safe.
    })),
  })
}

/** One request for the whole scope's resource catalog; entries carry their instance. */
export function useScopeResourcesQuery(view: ScopeView) {
  return useQuery({
    enabled: view.type !== "agent" || Boolean(view.agent_id),
    queryKey: queryKeys.scopeResources(view),
    queryFn: () => listScopeResources(view),
  })
}
