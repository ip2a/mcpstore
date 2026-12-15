import { useState, type FormEvent } from "react"
import { toast } from "sonner"

import {
  addServiceFromConfig,
  connectInstance,
  type ServiceRestartPolicy,
  type ServiceStartupPolicy,
} from "@/lib/api"
import { buildServiceLifecycleConfig } from "@/features/services/service-lifecycle"
import { persistKeyringEdits } from "@/features/services/keyring-credentials"
import { useI18n } from "@/lib/i18n-context"
import {
  DEFAULT_SERVICE_CONFIG_FIELDS,
  fieldsToConfig,
  type ServiceConfigFields,
  type ServiceConfigFormat,
} from "@/features/services/service-config-draft"
import type { AddServiceIntent } from "@/features/services/use-add-service-form"

function resolveIntent(event: FormEvent<HTMLFormElement>): AddServiceIntent {
  const submitter = (event.nativeEvent as SubmitEvent).submitter
  if (submitter instanceof HTMLButtonElement && submitter.value === "add-connect") {
    return "add-connect"
  }
  const data = new FormData(event.currentTarget)
  return data.get("intent") === "add-connect" ? "add-connect" : "add"
}

/**
 * Add-service form pinned to one agent scope (the Agents → scope "Add" row).
 *
 * Same payload as the general add form (`POST /services/:name` with
 * `_mcpstore.scopes.agents`), but the scope selector is replaced by the
 * fixed agent — the one thing this dialog does not let you change.
 */
export function useAgentAddServiceForm({
  agentId,
  onAdded,
}: {
  agentId: string
  onAdded: (connectedInstanceId?: string) => Promise<void>
}) {
  const [serviceName, setServiceName] = useState("")
  const [configFields, setConfigFields] = useState<ServiceConfigFields>(
    DEFAULT_SERVICE_CONFIG_FIELDS,
  )
  const [previewFormat, setPreviewFormat] = useState<ServiceConfigFormat>("json")
  const [startupPolicy, setStartupPolicy] = useState<ServiceStartupPolicy>("lazy")
  const [restartPolicy, setRestartPolicy] = useState<ServiceRestartPolicy>("no")
  const [submittingIntent, setSubmittingIntent] = useState<AddServiceIntent | null>(null)
  const { t } = useI18n()

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    const intent = resolveIntent(event)
    setSubmittingIntent(intent)
    try {
      const name = serviceName.trim()
      if (!name) throw new Error("Service name is required")
      const trimmedAgentId = agentId.trim()
      if (!trimmedAgentId) throw new Error("Agent ID is required")

      const config = fieldsToConfig(configFields)
      if (config.transport === "stdio" && !config.command) {
        throw new Error("stdio config requires command")
      }
      if (config.transport !== "stdio" && !config.url) {
        throw new Error("http config requires url")
      }
      const lifecycle = buildServiceLifecycleConfig({ startupPolicy, restartPolicy })

      await addServiceFromConfig({
        name,
        scope: { type: "agent", agent_id: trimmedAgentId },
        config,
        lifecycle,
        handshakeMode: configFields.handshakeMode,
        protocolVersion: configFields.protocolVersion,
      })

      // The keyring values are transient (never serialized into the config):
      // store them once the service exists and before any connect, which
      // needs them to authenticate. Best-effort.
      await persistKeyringEdits(
        { serviceName: name, scope: { type: "agent", agent_id: trimmedAgentId } },
        configFields,
        t,
      )

      if (intent === "add-connect") {
        const state = await connectInstance({
          service_name: name,
          scope: { type: "agent", agent_id: trimmedAgentId },
        })
        await onAdded(state.instance_id)
      } else {
        toast.success(t("agentAddServiceAdded", { agent: trimmedAgentId }))
        await onAdded()
      }
    } catch (err) {
      toast.error(err instanceof Error ? err.message : "Add service failed")
    } finally {
      setSubmittingIntent(null)
    }
  }

  return {
    configFields,
    onSubmit,
    previewFormat,
    restartPolicy,
    serviceName,
    setConfigFields,
    setPreviewFormat,
    setRestartPolicy,
    setServiceName,
    setStartupPolicy,
    startupPolicy,
    submitting: submittingIntent !== null,
    submittingIntent,
  }
}
