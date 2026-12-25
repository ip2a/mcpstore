import { useEffect, useMemo, useRef, useState } from "react"
import { CircleCheckBigIcon, LayoutTemplateIcon } from "lucide-react"
import { toast } from "sonner"

import { BasicCard, basicCardIconClassName } from "@/components/shared/basic-card"
import { CatalogDetailDrawer } from "@/components/shared/catalog-detail-drawer"
import { FluidCardGrid } from "@/components/shared/fluid-card-grid"
import { PageEmpty, PageError } from "@/components/shared/page-states"
import { PanelCard } from "@/components/shared/panel-card"
import { PromptListCard } from "@/components/shared/prompt-list-card"
import { ResourceListCard } from "@/components/shared/resource-list-card"
import {
  breadcrumbUppercase,
  WorkspaceBreadcrumb,
  type WorkspaceCrumb,
} from "@/components/shared/workspace-page-header"
import { ScrollPane } from "@/components/shared/scroll-pane"
import { ToolListCard } from "@/components/shared/tool-list-card"
import {
  ToolDetailDocBody,
  ToolDetailDocHeader,
  ToolPlaygroundAside,
} from "@/components/shared/tool-detail-playground"
import { toolDetailPlaygroundGrid } from "@/components/shared/tool-detail-section-layout"
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs"
import {
  useServiceAuthQuery,
  useServiceDetailQuery,
  useServicePromptsQuery,
  useServiceProjectedToolsQuery,
  useServiceResourceTemplatesQuery,
  useServiceResourcesQuery,
  useServiceStatusQuery,
} from "@/features/services/queries"
import { useToolArgsForm } from "@/features/tools/use-tool-args-form"
import { serializeToolArgs } from "@/lib/tool-args"
import { getOriginalToolName, toolKey } from "@/lib/tool-info"
import {
  resourceTemplateKey,
  resourceTemplateMimeType,
  resourceTemplateUri,
} from "@/lib/resource-template-info"
import {
  getInstancePrompt,
  readInstanceResource,
  type PromptInfo,
  type ResourceInfo,
  type ServiceInstance,
  type ServiceState,
  type ToolInfo,
} from "@/lib/api"
import { formatServiceLaunchLine } from "@/lib/service-info"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"
import { usePromptArgsForm } from "@/features/prompts/use-prompt-args-form"

import {
  ServiceOverviewPane,
  ServicePreviewActions,
  ServicePromptDetailPane,
  ServiceResourceDetailPane,
  ServiceResourceTemplateDetailPane,
  type ResourceSubTab,
  type ServiceDetailTab,
} from "@/features/services/service-panels"

function resourceKey(resource: ResourceInfo) {
  return resource.uri
}

function promptKey(prompt: PromptInfo) {
  return prompt.name
}

const catalogPaneClassName = "mt-0 flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden"

const selectedCardClassName = "border-sky-500/40 ring-1 ring-sky-500/25"

export function ServiceDetailView(props: {
  service: ServiceInstance
  busy: string | null
  refreshToken?: number
  onBack: () => void
  /** Crumbs before the service name — set by the menu that opened this detail. */
  trailPrefix?: WorkspaceCrumb[]
  onRunTool: (tool: ToolInfo, args: Record<string, unknown>) => void
  isToolRunning?: (tool: ToolInfo) => boolean
  onToolDetail: (
    tool: ToolInfo,
    service: ServiceInstance,
    statusReport?: ServiceState | null,
  ) => void
  /** Open the full primitive detail page (drawer Expand). */
  onOpenTool?: (instanceId: string, toolName: string) => void
  onOpenResource?: (instanceId: string, resourceUri: string) => void
  onOpenPrompt?: (instanceId: string, promptName: string) => void
  onConnect: () => void
  onDisconnect: () => void
  onRestart: () => void
  onDelete: () => void
}) {
  const { t } = useI18n()
  const [detailError, setDetailError] = useState<string | null>(null)
  const [activeTab, setActiveTab] = useState<ServiceDetailTab>("service")
  const [resourceSubTab, setResourceSubTab] = useState<ResourceSubTab>("items")
  const [selectedToolKey, setSelectedToolKey] = useState<string | null>(null)
  const [selectedResourceKey, setSelectedResourceKey] = useState<string | null>(null)
  const [selectedTemplateKey, setSelectedTemplateKey] = useState<string | null>(null)
  const [selectedPromptKey, setSelectedPromptKey] = useState<string | null>(null)
  const catalogAnchorRef = useRef<HTMLDivElement>(null)
  const [playgroundOpen, setPlaygroundOpen] = useState(false)
  const [resourceContent, setResourceContent] = useState<unknown>(null)
  const [readingResource, setReadingResource] = useState(false)
  const [promptContent, setPromptContent] = useState<unknown>(null)
  const [gettingPrompt, setGettingPrompt] = useState(false)
  const detailQuery = useServiceDetailQuery(props.service, true)
  const authQuery = useServiceAuthQuery(props.service)
  const statusQuery = useServiceStatusQuery(props.service, true)
  const resourcesQuery = useServiceResourcesQuery(props.service)
  const resourceTemplatesQuery = useServiceResourceTemplatesQuery(props.service)
  const promptsQuery = useServicePromptsQuery(props.service)
  const detail = detailQuery.data
  const statusReport = statusQuery.data
  const error = detailQuery.error || detailError
  const errorMessage =
    error instanceof Error ? error.message : error ? String(error) : t("serviceDetailLoadFailed")
  const loading =
    detailQuery.isFetching ||
    statusQuery.isFetching ||
    resourcesQuery.isFetching ||
    resourceTemplatesQuery.isFetching ||
    promptsQuery.isFetching
  const service = detail || props.service
  const endpoint = service.url || service.command || "-"
  // Prefer the route entry-projected list (same surface the global tools page
  // uses); fall back to the raw detail payload until it arrives.
  const projectedToolsQuery = useServiceProjectedToolsQuery(props.service)
  const tools = projectedToolsQuery.data?.length ? projectedToolsQuery.data : service.tools || []
  const resources = resourcesQuery.data || []
  const resourceTemplates = resourceTemplatesQuery.data || []
  const prompts = promptsQuery.data || []
  const serviceConfig = service.effective_config
  const transport = service.transport
  const launchLine = formatServiceLaunchLine(service)
  const description = String(serviceConfig?.description || "").trim()
  const configArgs = Array.isArray(serviceConfig?.args)
    ? serviceConfig.args.map(String).join(" ")
    : null
  const selectedTool = useMemo(() => {
    if (!selectedToolKey || !tools.length) return null
    return tools.find((tool) => toolKey(service.instance_id, tool) === selectedToolKey) || null
  }, [selectedToolKey, service.instance_id, tools])
  const selectedResource = useMemo(() => {
    if (!selectedResourceKey || !resources.length) return null
    return resources.find((resource) => resourceKey(resource) === selectedResourceKey) || null
  }, [resources, selectedResourceKey])
  const selectedTemplate = useMemo(() => {
    if (!selectedTemplateKey || !resourceTemplates.length) return null
    return (
      resourceTemplates.find((template) => resourceTemplateKey(template) === selectedTemplateKey) ||
      null
    )
  }, [resourceTemplates, selectedTemplateKey])
  const selectedPrompt = useMemo(() => {
    if (!selectedPromptKey || !prompts.length) return null
    return prompts.find((prompt) => promptKey(prompt) === selectedPromptKey) || null
  }, [prompts, selectedPromptKey])
  const {
    values: toolArgs,
    setField: setToolArg,
    schema: toolArgsSchema,
  } = useToolArgsForm(selectedTool)
  const { values: promptArgs, setField: setPromptArg } = usePromptArgsForm(selectedPrompt)
  const runningSelectedTool = Boolean(selectedTool && props.isToolRunning?.(selectedTool))

  const catalogOpen =
    (activeTab === "tools" && Boolean(selectedTool)) ||
    (activeTab === "prompts" && Boolean(selectedPrompt)) ||
    (activeTab === "resources" && resourceSubTab === "items" && Boolean(selectedResource)) ||
    (activeTab === "resources" && resourceSubTab === "templates" && Boolean(selectedTemplate))

  function clearCatalogSelection() {
    setSelectedToolKey(null)
    setSelectedPromptKey(null)
    setSelectedResourceKey(null)
    setSelectedTemplateKey(null)
  }

  function openCatalogDetailPage() {
    const instanceId = service.instance_id
    if (activeTab === "tools" && selectedTool && props.onOpenTool) {
      props.onOpenTool(instanceId, selectedTool.name)
      return
    }
    if (
      activeTab === "resources" &&
      resourceSubTab === "items" &&
      selectedResource &&
      props.onOpenResource
    ) {
      props.onOpenResource(instanceId, selectedResource.uri)
      return
    }
    if (activeTab === "prompts" && selectedPrompt && props.onOpenPrompt) {
      props.onOpenPrompt(instanceId, selectedPrompt.name)
    }
  }

  const canOpenCatalogDetail =
    (activeTab === "tools" && Boolean(selectedTool) && Boolean(props.onOpenTool)) ||
    (activeTab === "resources" &&
      resourceSubTab === "items" &&
      Boolean(selectedResource) &&
      Boolean(props.onOpenResource)) ||
    (activeTab === "prompts" && Boolean(selectedPrompt) && Boolean(props.onOpenPrompt))

  useEffect(() => {
    if (!tools.length) {
      setSelectedToolKey(null)
      return
    }
    if (
      selectedToolKey &&
      !tools.some((tool) => toolKey(service.instance_id, tool) === selectedToolKey)
    ) {
      setSelectedToolKey(null)
    }
  }, [selectedToolKey, service.instance_id, tools])

  useEffect(() => {
    if (!resources.length) {
      setSelectedResourceKey(null)
      return
    }
    if (
      selectedResourceKey &&
      !resources.some((resource) => resourceKey(resource) === selectedResourceKey)
    ) {
      setSelectedResourceKey(null)
    }
  }, [resources, selectedResourceKey])

  useEffect(() => {
    setResourceContent(null)
  }, [selectedResourceKey, service.instance_id])

  useEffect(() => {
    setPromptContent(null)
  }, [selectedPromptKey, service.instance_id])

  useEffect(() => {
    if (!resourceTemplates.length) {
      setSelectedTemplateKey(null)
      return
    }
    if (
      selectedTemplateKey &&
      !resourceTemplates.some((template) => resourceTemplateKey(template) === selectedTemplateKey)
    ) {
      setSelectedTemplateKey(null)
    }
  }, [resourceTemplates, selectedTemplateKey])

  useEffect(() => {
    if (!prompts.length) {
      setSelectedPromptKey(null)
      return
    }
    if (selectedPromptKey && !prompts.some((prompt) => promptKey(prompt) === selectedPromptKey)) {
      setSelectedPromptKey(null)
    }
  }, [prompts, selectedPromptKey])

  async function loadDetail() {
    try {
      setDetailError(null)
      const [nextDetail] = await Promise.all([detailQuery.refetch(), statusQuery.refetch()])
      if (nextDetail.error) throw nextDetail.error
    } catch (err) {
      const message = err instanceof Error ? err.message : t("serviceDetailLoadFailed")
      if (!detailQuery.error) setDetailError(message)
      toast.error(message)
    }
  }

  async function loadCatalog() {
    if (activeTab === "resources") {
      await Promise.all([resourcesQuery.refetch(), resourceTemplatesQuery.refetch()])
      return
    }
    if (activeTab === "prompts") await promptsQuery.refetch()
  }

  function refreshCurrentView() {
    if (activeTab === "service") {
      return Promise.all([loadDetail(), authQuery.refetch()])
    }
    return activeTab === "tools" ? loadDetail() : loadCatalog()
  }

  useEffect(() => {
    setActiveTab("service")
    setResourceSubTab("items")
    setSelectedToolKey(null)
    setSelectedPromptKey(null)
    setSelectedResourceKey(null)
    setSelectedTemplateKey(null)
    setPlaygroundOpen(false)
  }, [props.service.instance_id])

  useEffect(() => {
    void loadDetail()
  }, [props.refreshToken, props.service.instance_id])

  useEffect(() => {
    if (activeTab === "prompts" || activeTab === "resources") void loadCatalog()
  }, [activeTab, props.service.instance_id])

  async function onReadSelectedResource() {
    if (!selectedResource) return
    setReadingResource(true)
    try {
      const result = await readInstanceResource(service, selectedResource.uri)
      setResourceContent(result)
    } catch (err) {
      const message = err instanceof Error ? err.message : t("readResourceFailed")
      toast.error(message)
    } finally {
      setReadingResource(false)
    }
  }

  async function onGetSelectedPrompt() {
    if (!selectedPrompt) return
    setGettingPrompt(true)
    try {
      const result = await getInstancePrompt(service, selectedPrompt.name, promptArgs)
      setPromptContent(result)
    } catch (err) {
      const message = err instanceof Error ? err.message : t("getPromptFailed")
      toast.error(message)
    } finally {
      setGettingPrompt(false)
    }
  }

  const previewActionsProps = {
    activeTab,
    resourceSubTab,
    loading,
    service,
    onRefresh: refreshCurrentView,
    onConnect: props.onConnect,
    onDisconnect: props.onDisconnect,
    busy: props.busy,
    // When the catalog drawer is open, only Refresh stays in the outer toolbar.
    onRun:
      !catalogOpen && activeTab === "tools" && selectedTool
        ? () => props.onRunTool(selectedTool, serializeToolArgs(toolArgs, toolArgsSchema))
        : undefined,
    runningTool: runningSelectedTool,
    onDetail:
      !catalogOpen && activeTab === "tools" && selectedTool
        ? () => props.onToolDetail(selectedTool, service, statusReport)
        : undefined,
    onReadResource:
      !catalogOpen && activeTab === "resources" && resourceSubTab === "items" && selectedResource
        ? () => void onReadSelectedResource()
        : undefined,
    readingResource,
    onGetPrompt:
      !catalogOpen && activeTab === "prompts" && selectedPrompt
        ? () => void onGetSelectedPrompt()
        : undefined,
    gettingPrompt,
    playgroundOpen,
    onTogglePlayground:
      !catalogOpen &&
      ((activeTab === "tools" && selectedTool) ||
        (activeTab === "resources" && resourceSubTab === "items" && selectedResource) ||
        (activeTab === "prompts" && selectedPrompt))
        ? () => setPlaygroundOpen((open) => !open)
        : undefined,
  }

  function renderServiceDetail() {
    return (
      <div className="flex min-h-0 flex-col overflow-hidden">
        {error ? (
          <ScrollPane className="flex-1">
            <PageError
              title={t("serviceDetailLoadFailed")}
              message={errorMessage}
              onRefresh={refreshCurrentView}
            />
          </ScrollPane>
        ) : (
          <ScrollPane className="flex-1" innerClassName="px-4 py-4">
            <ServiceOverviewPane
              service={service}
              description={description}
              transport={transport}
              launchLine={launchLine}
              configArgs={configArgs}
              endpoint={String(endpoint)}
            />
          </ScrollPane>
        )}
      </div>
    )
  }

  function renderCatalogDetail() {
    return (
      <div className="flex h-full min-h-0 flex-1 flex-col overflow-hidden">
        {error ? (
          <ScrollPane className="flex-1" innerClassName="px-4 py-4">
            <PageError
              title={t("serviceDetailLoadFailed")}
              message={errorMessage}
              onRefresh={refreshCurrentView}
            />
          </ScrollPane>
        ) : activeTab === "tools" && selectedTool ? (
          <div
            className={cn(
              toolDetailPlaygroundGrid,
              "min-h-0 flex-1 px-4 pb-4 pt-3",
              !playgroundOpen && "@min-[42rem]:grid-cols-1",
            )}
          >
            <div className="flex min-h-0 min-w-0 flex-col overflow-hidden">
              <ScrollPane className="min-h-0 flex-1">
                <ToolDetailDocHeader
                  tool={selectedTool}
                  serviceName={service.service_name}
                  scope={service.scope}
                />
                <ToolDetailDocBody
                  tool={selectedTool}
                  toolArgs={toolArgs}
                  onToolArgChange={setToolArg}
                  serviceName={service.service_name}
                  scope={service.scope}
                  originalToolName={getOriginalToolName(selectedTool)}
                />
              </ScrollPane>
            </div>
            {playgroundOpen ? (
              <ToolPlaygroundAside
                tool={selectedTool}
                instanceId={service.instance_id}
                toolArgs={toolArgs}
                toolArgsSchema={toolArgsSchema}
              />
            ) : null}
          </div>
        ) : activeTab === "resources" && resourceSubTab === "items" && selectedResource ? (
          <div className="flex min-h-0 flex-1 flex-col overflow-hidden px-4 pb-4 pt-3">
            <ServiceResourceDetailPane
              resource={selectedResource}
              service={service}
              playgroundOpen={playgroundOpen}
              onRead={() => void onReadSelectedResource()}
              reading={readingResource}
              content={resourceContent}
            />
          </div>
        ) : activeTab === "prompts" && selectedPrompt ? (
          <div className="flex min-h-0 flex-1 flex-col overflow-hidden px-4 pb-4 pt-3">
            <ServicePromptDetailPane
              prompt={selectedPrompt}
              service={service}
              promptArgs={promptArgs}
              onPromptArgChange={setPromptArg}
              playgroundOpen={playgroundOpen}
              onGet={() => void onGetSelectedPrompt()}
              getting={gettingPrompt}
              content={promptContent}
            />
          </div>
        ) : activeTab === "resources" && resourceSubTab === "templates" && selectedTemplate ? (
          <ScrollPane className="flex-1" innerClassName="px-4 pb-4 pt-3">
            <ServiceResourceTemplateDetailPane template={selectedTemplate} service={service} />
          </ScrollPane>
        ) : null}
      </div>
    )
  }

  const catalogDrawerTitle =
    (activeTab === "tools" && selectedTool?.name) ||
    (activeTab === "prompts" && (selectedPrompt?.title || selectedPrompt?.name)) ||
    (activeTab === "resources" &&
      resourceSubTab === "templates" &&
      selectedTemplate &&
      (selectedTemplate.title || selectedTemplate.name || resourceTemplateUri(selectedTemplate))) ||
    (activeTab === "resources" &&
      selectedResource &&
      (selectedResource.title || selectedResource.name || selectedResource.uri)) ||
    t("details")

  const headerSubtitle = [transport, description].filter(Boolean).join(" · ")
  const defaultTrailPrefix = useMemo((): WorkspaceCrumb[] => {
    const scopeLabel = breadcrumbUppercase(
      service.scope.type === "store"
        ? t("store")
        : service.scope.type === "agent"
          ? service.scope.agent_id
          : t("filterAll"),
    )
    return [
      { label: t("servicesWorkspaceTitle"), onClick: props.onBack },
      { label: scopeLabel, onClick: props.onBack },
    ]
  }, [props.onBack, service.scope, t])
  const trailPrefix = props.trailPrefix ?? defaultTrailPrefix
  const headerCrumbs = useMemo(() => {
    const crumbs: WorkspaceCrumb[] = [
      ...trailPrefix,
      {
        label: service.service_name,
        onClick:
          activeTab === "service"
            ? undefined
            : () => {
                setActiveTab("service")
                clearCatalogSelection()
              },
      },
    ]

    if (activeTab === "tools") {
      crumbs.push({
        label: breadcrumbUppercase(t("tools")),
        onClick: selectedTool ? () => clearCatalogSelection() : undefined,
      })
      if (selectedTool) crumbs.push({ label: selectedTool.name })
      return crumbs
    }

    if (activeTab === "prompts") {
      crumbs.push({
        label: breadcrumbUppercase(t("prompts")),
        onClick: selectedPrompt ? () => clearCatalogSelection() : undefined,
      })
      if (selectedPrompt) {
        crumbs.push({ label: selectedPrompt.title || selectedPrompt.name })
      }
      return crumbs
    }

    if (activeTab === "resources") {
      const hasLeaf =
        (resourceSubTab === "templates" && selectedTemplate) ||
        (resourceSubTab !== "templates" && selectedResource)
      crumbs.push({
        label: breadcrumbUppercase(t("resources")),
        onClick: hasLeaf ? () => clearCatalogSelection() : undefined,
      })
      if (resourceSubTab === "templates" && selectedTemplate) {
        crumbs.push({
          label:
            selectedTemplate.title ||
            selectedTemplate.name ||
            resourceTemplateUri(selectedTemplate),
        })
      } else if (selectedResource) {
        crumbs.push({
          label: selectedResource.title || selectedResource.name || selectedResource.uri,
        })
      }
      return crumbs
    }

    return crumbs
  }, [
    activeTab,
    resourceSubTab,
    selectedPrompt,
    selectedResource,
    selectedTemplate,
    selectedTool,
    service.service_name,
    t,
    trailPrefix,
  ])

  const scopeLabel = service.scope.type === "store" ? "store" : service.scope.agent_id

  return (
    <>
      <WorkspaceBreadcrumb
        ariaLabel={t("serviceDetail")}
        crumbs={headerCrumbs}
        subtitle={headerSubtitle || undefined}
      />

      <PanelCard className="@container flex h-full min-h-0 flex-1 flex-col gap-0 overflow-hidden p-0">
        <Tabs
          value={activeTab}
          onValueChange={(value) => {
            setActiveTab(value as ServiceDetailTab)
            clearCatalogSelection()
            setPlaygroundOpen(false)
          }}
          className="flex min-h-0 flex-1 flex-col gap-3 overflow-hidden px-4 pt-2 pb-2"
        >
          <div className="flex min-w-0 shrink-0 items-center gap-3">
            <TabsList variant="line" className="h-9 w-fit shrink-0 justify-start">
              <TabsTrigger value="service">{t("service")}</TabsTrigger>
              <TabsTrigger value="prompts">{t("prompts")}</TabsTrigger>
              <TabsTrigger value="tools">{t("tools")}</TabsTrigger>
              <TabsTrigger value="resources">{t("resources")}</TabsTrigger>
            </TabsList>
            <ServicePreviewActions {...previewActionsProps} className="ml-auto" />
          </div>

          <div
            ref={catalogAnchorRef}
            className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden"
          >
            <TabsContent
              value="service"
              className="mt-0 flex min-h-0 flex-1 flex-col overflow-hidden"
            >
              {renderServiceDetail()}
            </TabsContent>

            <TabsContent value="tools" className={catalogPaneClassName}>
              {tools.length ? (
                <ScrollPane className="min-h-0 flex-1" innerClassName="px-0 py-2">
                  <FluidCardGrid>
                    {tools.map((tool) => {
                      const key = toolKey(service.instance_id, tool)
                      return (
                        <ToolListCard
                          key={key}
                          className={cn(key === selectedToolKey && selectedCardClassName)}
                          instance={service}
                          tool={tool}
                          onSelect={() => {
                            setSelectedToolKey(key)
                            setPlaygroundOpen(false)
                          }}
                        />
                      )
                    })}
                  </FluidCardGrid>
                </ScrollPane>
              ) : (
                <PageEmpty title={t("noFound")} />
              )}
            </TabsContent>

            <TabsContent value="prompts" className={catalogPaneClassName}>
              {prompts.length ? (
                <ScrollPane className="min-h-0 flex-1" innerClassName="px-0 py-2">
                  <FluidCardGrid>
                    {prompts.map((prompt) => {
                      const key = promptKey(prompt)
                      return (
                        <PromptListCard
                          key={key}
                          className={cn(key === selectedPromptKey && selectedCardClassName)}
                          instance={service}
                          prompt={prompt}
                          onSelect={() => {
                            setSelectedPromptKey(key)
                            setPlaygroundOpen(false)
                          }}
                        />
                      )
                    })}
                  </FluidCardGrid>
                </ScrollPane>
              ) : (
                <PageEmpty title={t("noFound")} />
              )}
            </TabsContent>

            <TabsContent value="resources" className={catalogPaneClassName}>
              {resources.length || resourceTemplates.length ? (
                <ScrollPane className="min-h-0 flex-1" innerClassName="px-0 py-2">
                  <FluidCardGrid>
                    {resources.map((resource) => {
                      const key = resourceKey(resource)
                      const selected = resourceSubTab === "items" && key === selectedResourceKey
                      return (
                        <ResourceListCard
                          key={`resource:${key}`}
                          className={cn(selected && selectedCardClassName)}
                          instance={service}
                          resource={resource}
                          onSelect={() => {
                            setResourceSubTab("items")
                            setSelectedResourceKey(key)
                            setSelectedTemplateKey(null)
                            setPlaygroundOpen(false)
                          }}
                        />
                      )
                    })}
                    {resourceTemplates.map((template) => {
                      const key = resourceTemplateKey(template)
                      const mimeType = resourceTemplateMimeType(template)
                      const uriTemplate = resourceTemplateUri(template)
                      const displayName =
                        template.title?.trim() || template.name?.trim() || uriTemplate
                      const description = template.description?.trim() || uriTemplate
                      const selected = resourceSubTab === "templates" && key === selectedTemplateKey
                      return (
                        <BasicCard
                          key={`template:${key}`}
                          className={cn(selected && selectedCardClassName)}
                          onClick={() => {
                            setResourceSubTab("templates")
                            setSelectedTemplateKey(key)
                            setSelectedResourceKey(null)
                            setPlaygroundOpen(false)
                          }}
                          icon={<LayoutTemplateIcon className={basicCardIconClassName} />}
                          title={displayName}
                          subtitle={
                            <>
                              <CircleCheckBigIcon className="size-3.5 shrink-0" />
                              <span className="truncate">{service.service_name}</span>
                            </>
                          }
                          body={
                            <>
                              <p className="truncate">{description || t("noDescription")}</p>
                              {mimeType ? (
                                <p className="truncate font-mono lowercase">{mimeType}</p>
                              ) : (
                                <p className="truncate text-muted-foreground/60">&nbsp;</p>
                              )}
                            </>
                          }
                          footer={
                            <p className="truncate">
                              by <span className="text-[#0077c2]">{scopeLabel}</span>
                            </p>
                          }
                        />
                      )
                    })}
                  </FluidCardGrid>
                </ScrollPane>
              ) : (
                <PageEmpty title={t("noFound")} />
              )}
            </TabsContent>
          </div>
        </Tabs>
      </PanelCard>

      <CatalogDetailDrawer
        open={catalogOpen}
        onOpenDetail={canOpenCatalogDetail ? openCatalogDetailPage : undefined}
        onClose={clearCatalogSelection}
        title={String(catalogDrawerTitle)}
        anchorRef={catalogAnchorRef}
      >
        {renderCatalogDetail()}
      </CatalogDetailDrawer>
    </>
  )
}
