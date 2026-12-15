import { useMutation, useQuery } from "@tanstack/react-query"

import { getDaemonStatus, getMeta, updateSettings } from "@/lib/api"
import { queryKeys } from "@/lib/query-keys"

export function useSettingsMetaQuery(enabled = true) {
  return useQuery({
    enabled,
    queryKey: queryKeys.meta,
    queryFn: getMeta,
  })
}

export function useDaemonStatusQuery(enabled = true) {
  return useQuery({
    enabled,
    queryKey: queryKeys.daemonStatus,
    queryFn: getDaemonStatus,
  })
}

export function useUpdateSettingsMutation() {
  return useMutation({ mutationKey: queryKeys.settings, mutationFn: updateSettings })
}
