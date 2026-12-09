import { useEffect, useMemo, useState, type FormEvent } from "react"
import { useQueryClient } from "@tanstack/react-query"
import { toast } from "sonner"

import {
  fieldsToConfig,
  movesKeyringSlot,
  serviceInstanceToFields,
  type KeyringPresence,
  type ServiceConfigFields,
  type ServiceConfigFormat,
} from "@/features/services/service-config-draft"
import { getServiceScopeDescriptor, updateServiceScope } from "@/lib/api"
import type { ServiceInstance } from "@/lib/api"
import { useI18n } from "@/lib/i18n-context"
import { useServiceAuthQuery } from "@/features/services/queries"
import { persistKeyringEdits } from "@/features/services/keyring-credentials"
import { queryKeys } from "@/lib/query-keys"

export function useEditServiceForm({
  onCancel,
  onUpdated,
  service,
}: {
  onCancel: () => void
  onUpdated: () => Promise<void>
  service: ServiceInstance
}) {
  // The four saved-config members the form is seeded from, kept apart from the
  // service object: the detail query polls while the service connects, and
  // reseeding on every state refresh would wipe the edit in progress (a typed
  // keyring value cannot be recovered).
  const { effective_config: savedConfig, transport, command, url } = service
  const initialFields = useMemo(
    () => serviceInstanceToFields({ effective_config: savedConfig, transport, command, url }),
    [savedConfig, transport, command, url],
  )
  const [configFields, setConfigFields] = useState<ServiceConfigFields>(initialFields)
  const [previewFormat, setPreviewFormat] = useState<ServiceConfigFormat>("json")
  const [submitting, setSubmitting] = useState(false)
  const { t } = useI18n()
  const queryClient = useQueryClient()
  // The form shows whether the keyring already holds a value for the grant
  // being saved; an unreadable or not-yet-loaded status is "unknown", never
  // "absent". An edit that moves the slot leaves the stored value behind.
  const stored = useServiceAuthQuery(service).data
  const slotMoved = movesKeyringSlot(initialFields, configFields)
  const keyring: KeyringPresence = {
    client_secret_stored: slotMoved ? false : stored?.client_secret_stored,
    private_key_stored: slotMoved ? false : stored?.private_key_stored,
    detached: slotMoved && Boolean(stored?.client_secret_stored || stored?.private_key_stored),
  }

  useEffect(() => {
    setConfigFields(initialFields)
  }, [initialFields])

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    setSubmitting(true)
    try {
      const config = fieldsToConfig(configFields)
      if (configFields.transport === "stdio" && !config.command) {
        throw new Error("stdio config requires command")
      }
      if (configFields.transport !== "stdio" && !config.url) {
        throw new Error("http config requires url")
      }

      // The PUT replaces the whole descriptor, and this form does not own
      // lifecycle: echo back the current one so saving never drops it.
      const descriptor = await getServiceScopeDescriptor({
        serviceName: service.service_name,
        scope: service.scope,
      })
      await updateServiceScope({
        serviceName: service.service_name,
        scope: service.scope,
        transport: configFields.transport,
        commandOrUrl: "",
        config,
        handshakeMode: configFields.handshakeMode,
        protocolVersion: configFields.protocolVersion,
        ...(descriptor?.lifecycle ? { lifecycle: descriptor.lifecycle } : {}),
      })
      toast.success("Service updated")
      // The keyring values are transient (never serialized into the config):
      // apply their edits after the descriptor save, which keyed their slot.
      // Best-effort — a keyring failure must not undo the saved service.
      const pending = await persistKeyringEdits(
        { serviceName: service.service_name, scope: service.scope },
        configFields,
        t,
      )
      setConfigFields((fields) => ({ ...fields, ...pending }))
      // The stored-value flags belong to the slot of the saved grant, and the
      // keyring writes just changed them. The status query stays fresh for
      // 30 s: refetch it, or the next form shows the old presence (a saved
      // value as absent, a removed one as stored).
      await queryClient.invalidateQueries({
        queryKey: queryKeys.instanceAuth({
          service_name: service.service_name,
          scope: service.scope,
        }),
      })

      await onUpdated()
      onCancel()
    } catch (err) {
      toast.error(err instanceof Error ? err.message : "Update service failed")
    } finally {
      setSubmitting(false)
    }
  }

  return {
    configFields,
    keyring,
    onSubmit,
    previewFormat,
    setConfigFields,
    setPreviewFormat,
    submitting,
  }
}
