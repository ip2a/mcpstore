import { useMemo, useState } from "react"
import { DropdownMenu as MenuPrimitive } from "radix-ui"

import "./existing-service-genie.css"

import { useScopeServicesQuery, useScopesQuery } from "@/features/agents/queries"
import { useAddServiceForm } from "@/features/services/use-add-service-form"
import { AddServicePlaygroundAside } from "@/features/services/add-service-playground-aside"
import { ServiceConfigFormFields } from "@/features/services/service-config-form-fields"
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
import type { ScopeView, ServiceInstance } from "@/lib/api"
import { cn } from "@/lib/utils"

export function AddServiceForm({
  className,
  initialScope,
  onAdded,
  onCancel,
  showActions = true,
}: {
  className?: string
  initialScope?: ScopeView
  onAdded: () => Promise<void>
  onCancel?: () => void
  showActions?: boolean
}) {
  const [menuBoundary, setMenuBoundary] = useState<HTMLFormElement | null>(null)
  const { t } = useI18n()
  const scopesQuery = useScopesQuery()
  const scopeOptions = useMemo(() => {
    const options: Array<{ value: string; label: string }> = []
    for (const summary of scopesQuery.data ?? []) {
      if (summary.scope.type === "store") {
        options.push({ value: "store", label: t("store") })
      } else if (summary.scope.type === "agent") {
        const id = summary.scope.agent_id.trim()
        if (id) options.push({ value: id, label: id })
      }
    }
    return options
  }, [scopesQuery.data, t])
  const storeServicesQuery = useScopeServicesQuery({ type: "store" })
  const existingServices = storeServicesQuery.data ?? []
  const {
    agentId,
    configFields,
    onSubmit,
    previewFormat,
    restartPolicy,
    scope,
    serviceName,
    setAgentId,
    setConfigFields,
    setPreviewFormat,
    setRestartPolicy,
    setScope,
    setServiceName,
    setStartupPolicy,
    startupPolicy,
    submitting,
    submittingIntent,
  } = useAddServiceForm({
    initialScope,
    onAdded,
    onBack: () => onCancel?.(),
  })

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
              <span className="max-w-[45%] shrink-0 truncate text-right text-xs text-muted-foreground">
                by{" "}
                <span className="text-[#0077c2]">
                  {service.scope.type === "store" ? "store" : service.scope.agent_id}
                </span>
              </span>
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
      <div className="grid min-h-0 flex-1 grid-cols-1 grid-rows-[minmax(0,1fr)_auto] gap-4 overflow-hidden px-4 pb-4 pt-0 @min-[560px]:grid-cols-[minmax(0,25rem)_minmax(280px,1fr)] @min-[560px]:grid-rows-1 @min-[560px]:gap-5 @min-[560px]:px-5 @min-[560px]:pb-4">
        <ScrollPane className="min-h-0 pt-4 @min-[560px]:min-h-0">
          <FieldGroup className="gap-5 pr-1">
            <div className="grid gap-4 sm:grid-cols-[minmax(0,1fr)_auto] sm:items-end">
              <Field>
                <FieldLabel htmlFor="name">{t("name")}</FieldLabel>
                <Input
                  id="name"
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
          scope={scope}
          scopeOptions={scopeOptions}
          showLifecycleTab
          showScopeTab
          startupPolicy={startupPolicy}
          onAgentIdChange={setAgentId}
          onFieldsChange={setConfigFields}
          onNameChange={setServiceName}
          onPreviewFormatChange={setPreviewFormat}
          onRestartPolicyChange={setRestartPolicy}
          onScopeChange={setScope}
          onStartupPolicyChange={setStartupPolicy}
        />
      </div>

      {showActions ? (
        <div className="shrink-0 border-t px-4 py-3 sm:px-6">
          {onCancel ? (
            <DialogFormFooter
              className="flex-row flex-wrap justify-end"
              start={fillFromExistingButton}
              onCancel={onCancel}
              submitLabel={submittingIntent === "add" ? t("adding") : t("addServiceOnly")}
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
          ) : (
            <div className="flex items-center justify-between gap-2">
              {fillFromExistingButton}
              <div className="flex items-center gap-2">
                <Button
                  type="submit"
                  name="intent"
                  value="add"
                  variant="outline"
                  disabled={submitting}
                >
                  {submittingIntent === "add" ? <Spinner data-icon="inline-start" /> : null}
                  {submittingIntent === "add" ? t("adding") : t("addServiceOnly")}
                </Button>
                <Button type="submit" name="intent" value="add-connect" disabled={submitting}>
                  {submittingIntent === "add-connect" ? <Spinner data-icon="inline-start" /> : null}
                  {submittingIntent === "add-connect" ? t("adding") : t("addServiceAndConnect")}
                </Button>
              </div>
            </div>
          )}
        </div>
      ) : null}
    </form>
  )
}
