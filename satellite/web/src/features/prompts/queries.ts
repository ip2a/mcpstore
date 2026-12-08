import { useQuery, useQueries } from "@tanstack/react-query"

import {
  listInstancePrompts,
  listScopePrompts,
  type ScopeView,
  type ServiceInstance,
} from "@/lib/api"
import { queryKeys } from "@/lib/query-keys"

/** Per-instance prompts query — detail views only; the catalog page uses the scope aggregate. */
export function useInstancePromptsQueries(instances: ServiceInstance[]) {
  return useQueries({
    queries: instances.map((instance) => ({
      queryKey: queryKeys.instancePrompts(instance),
      queryFn: () => listInstancePrompts(instance),
      // Listing no longer auto-connects (backend), so a retry can never
      // trigger a connect storm — default retry/focus behavior is safe.
    })),
  })
}

/** One request for the whole scope's prompt catalog; entries carry their instance. */
export function useScopePromptsQuery(view: ScopeView) {
  return useQuery({
    enabled: view.type !== "agent" || Boolean(view.agent_id),
    queryKey: queryKeys.scopePrompts(view),
    queryFn: () => listScopePrompts(view),
  })
}
