import { useEffect, useMemo, useState, type FormEvent } from "react"
import { toast } from "sonner"

import {
  fieldsToConfig,
  serviceInstanceToFields,
  type ServiceConfigFields,
  type ServiceConfigFormat,
} from "@/features/services/service-config-draft"
import { getServiceScopeDescriptor, saveServiceClientSecret, updateServiceScope } from "@/lib/api"
import type { ServiceInstance } from "@/lib/api"

export function useEditServiceForm({
  onCancel,
  onUpdated,
  service,
}: {
  onCancel: () => void
  onUpdated: () => Promise<void>
  service: ServiceInstance
}) {
  const initialFields = useMemo(() => serviceInstanceToFields(service), [service])
  const [configFields, setConfigFields] = useState<ServiceConfigFields>(initialFields)
  const [previewFormat, setPreviewFormat] = useState<ServiceConfigFormat>("json")
  const [submitting, setSubmitting] = useState(false)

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

      // The client secret is transient (never serializes into the config):
      // persist it to the keyring after the descriptor save. Best-effort —
      // a keyring failure must not undo the saved service.
      const clientSecret = configFields.oauthClientSecret?.trim()
      if (clientSecret) {
        try {
          await saveServiceClientSecret({
            serviceName: service.service_name,
            scope: service.scope,
            clientSecret,
          })
          setConfigFields((fields) => ({ ...fields, oauthClientSecret: "" }))
        } catch (err) {
          toast.warning(err instanceof Error ? err.message : "Saving the client secret failed")
        }
      }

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
    onSubmit,
    previewFormat,
    setConfigFields,
    setPreviewFormat,
    submitting,
  }
}
