import { useState } from "react"
import { DropdownMenu as MenuPrimitive } from "radix-ui"

import "./existing-service-genie.css"

import { useScopeServicesQuery } from "@/features/agents/queries"
import { useAgentAddServiceForm } from "@/features/services/use-agent-add-service-form"
import { ServiceConfigFormFields } from "@/features/services/service-config-form-fields"
import { AddServicePlaygroundAside } from "@/features/services/add-service-playground-aside"
import {
  getUiTransportMode,
  resolveHttpTransport,
  serviceInstanceToFields,
} from "@/features/services/service-config-draft"
import { DefaultServiceIcon } from "@/components/shared/default-service-icon"
import { McpIcon } from "@/components/shared/mcp-icon"
import { DialogFormFooter } from "@/components/shared/dialog-form"
import { ScrollPane } from "@/components/shared/scroll-pane"
import { Button } from "@/components/ui/button"
import { DropdownMenu, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { Field, FieldGroup, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { Spinner } from "@/components/ui/spinner"
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { useI18n } from "@/lib/i18n-context"
import type { ServiceInstance } from "@/lib/api"
import { cn } from "@/lib/utils"

/**
 * Add-service form pinned to one agent scope (the Agents → scope "Add" row).
 *
 * Mirrors `AddServiceForm` with one deliberate difference: the scope selector
 * is replaced by the fixed agent id — the target scope is decided by the page
 * that opened the dialog, so it is the one member that is not configurable.
 * Everything the general form offers (transport, command/args/env for stdio,
 * URL/headers/auth for http, preview, lifecycle profile) stays editable.
 */
export function AgentAddServiceForm({
  agentId,
  className,
  onAdded,
  onCancel,
}: {
  agentId: string
  className?: string
  onAdded: (connectedInstanceId?: string) => Promise<void>
  onCancel?: () => void
}) {
  const [menuBoundary, setMenuBoundary] = useState<HTMLFormElement | null>(null)
  const { t } = useI18n()
  const {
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
    submitting,
    submittingIntent,
  } = useAgentAddServiceForm({ agentId, onAdded })

  const connectionMode = getUiTransportMode(configFields.transport)

  function onConnectionModeChange(mode: "stdio" | "http") {
    setConfigFields({
      ...configFields,
      transport: resolveHttpTransport(mode, configFields.transport),
      ...(mode === "http" ? { envText: "" } : {}),
    })
  }

  function fillFromExisting(service: ServiceInstance) {
    setServiceName(service.service_name)
    setConfigFields(serviceInstanceToFields(service))
  }

  const storeServicesQuery = useScopeServicesQuery({ type: "store" })
  const existingServices = storeServicesQuery.data ?? []
  const fillFromExistingButton = (
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <Button type="button" variant="outline" disabled={submitting}>
          {t("fillFromExistingService")}
        </Button>
      </DropdownMenuTrigger>
      <MenuPrimitive.Content
        side="top"
        align="start"
        sideOffset={8}
        collisionBoundary={menuBoundary}
        collisionPadding={8}
        className="existing-service-genie"
      >
        {storeServicesQuery.isPending ? (
          <DropdownMenuItem disabled>{t("loading")}</DropdownMenuItem>
        ) : existingServices.length === 0 ? (
          <DropdownMenuItem disabled>{t("noServices")}</DropdownMenuItem>
        ) : (
          existingServices.map((service) => (
            <DropdownMenuItem key={service.instance_id} onClick={() => fillFromExisting(service)}>
              <McpIcon
                icons={service.icons ?? service.mcp?.serverInfo?.icons}
                className="size-5 shrink-0"
                fallback={<DefaultServiceIcon className="size-5 shrink-0 text-muted-foreground" />}
              />
              <span className="min-w-0 flex-1">{service.service_name}</span>
            </DropdownMenuItem>
          ))
        )}
      </MenuPrimitive.Content>
    </DropdownMenu>
  )

  return (
    <form
      ref={setMenuBoundary}
      className={cn("@container flex min-h-0 flex-1 flex-col", className)}
      onSubmit={onSubmit}
    >
      <div className="grid min-h-0 flex-1 grid-cols-1 grid-rows-[minmax(0,1fr)_auto] gap-4 overflow-hidden px-4 pb-4 @min-[560px]:grid-cols-[minmax(0,25rem)_minmax(280px,1fr)] @min-[560px]:grid-rows-1 @min-[560px]:gap-5 @min-[560px]:px-5 @min-[560px]:pb-4">
        <ScrollPane className="min-h-0 pt-4 @min-[560px]:min-h-0">
          <FieldGroup className="gap-5 pr-1">
            <div className="grid gap-4 sm:grid-cols-[minmax(0,1fr)_auto] sm:items-end">
              <Field>
                <FieldLabel htmlFor="agent-add-service-name">{t("name")}</FieldLabel>
                <Input
                  id="agent-add-service-name"
                  name="name"
                  value={serviceName}
                  placeholder="github"
                  required
                  autoFocus
                  onChange={(event) => setServiceName(event.target.value)}
                />
              </Field>

              <Field className="sm:min-w-[10rem]">
                <FieldLabel>{t("transport")}</FieldLabel>
                <Tabs
                  value={connectionMode}
                  onValueChange={(value) => onConnectionModeChange(value as "stdio" | "http")}
                >
                  <TabsList className="grid h-9 w-full grid-cols-2">
                    <TabsTrigger value="stdio">stdio</TabsTrigger>
                    <TabsTrigger value="http">http</TabsTrigger>
                  </TabsList>
                </Tabs>
              </Field>
            </div>

            <ServiceConfigFormFields fields={configFields} onFieldsChange={setConfigFields} />
          </FieldGroup>
        </ScrollPane>

        <AddServicePlaygroundAside
          agentId={agentId}
          className="min-h-0 max-h-[min(40dvh,20rem)] overflow-hidden pt-2 @min-[560px]:max-h-none"
          fields={configFields}
          name={serviceName}
          previewFormat={previewFormat}
          restartPolicy={restartPolicy}
          scope="agent"
          scopeOptions={[{ value: agentId, label: agentId }]}
          showLifecycleTab
          showScopeTab={false}
          startupPolicy={startupPolicy}
          onFieldsChange={setConfigFields}
          onNameChange={setServiceName}
          onPreviewFormatChange={setPreviewFormat}
          onRestartPolicyChange={setRestartPolicy}
          onStartupPolicyChange={setStartupPolicy}
        />
      </div>

      {onCancel ? (
        <div className="shrink-0 border-t px-4 py-3 sm:px-6">
          <DialogFormFooter
            className="flex-row flex-wrap justify-end"
            start={fillFromExistingButton}
            onCancel={onCancel}
            submitLabel={submittingIntent === "add" ? t("adding") : t("agentAddServiceSubmit")}
            submitting={submittingIntent === "add"}
            submitDisabled={submitting}
            submitButtonProps={{
              name: "intent",
              value: "add",
              variant: "outline",
            }}
          >
            <Button type="submit" name="intent" value="add-connect" disabled={submitting}>
              {submittingIntent === "add-connect" ? <Spinner data-icon="inline-start" /> : null}
              {submittingIntent === "add-connect" ? t("adding") : t("addServiceAndConnect")}
            </Button>
          </DialogFormFooter>
        </div>
      ) : null}
    </form>
  )
}
