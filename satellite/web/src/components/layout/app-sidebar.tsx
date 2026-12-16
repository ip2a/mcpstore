import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ComponentType,
  type CSSProperties,
  type SVGProps,
} from "react"
import { CircleAlertIcon, DownloadIcon, RotateCwIcon } from "lucide-react"

import { type AppView, useNavSections } from "@/app/app-view"
import { MarkIcon } from "@/components/shared/mark-icon"
import {
  shouldShowSidebarUpdate,
  updateStatusText,
  useDesktopUpdate,
} from "@/features/settings/desktop-update"
import { useI18n } from "@/lib/i18n-context"
import { cn } from "@/lib/utils"

import {
  SIDEBAR_LABEL_MIN_PX,
  SIDEBAR_MIN_PX,
  useElasticSidebarWidth,
} from "./use-elastic-sidebar-width"

type SidebarMode = "full" | "rail"
type SidebarIcon = ComponentType<SVGProps<SVGSVGElement>>

function modeForWidth(width: number): SidebarMode {
  return width <= SIDEBAR_MIN_PX + 0.5 ? "rail" : "full"
}

function SidebarItem({
  active,
  ariaLabel,
  icon: Icon,
  label,
  mode,
  onSelect,
  buttonRef,
  onHoverChange,
}: {
  active: boolean
  ariaLabel?: string
  icon: SidebarIcon
  label?: string
  mode: SidebarMode
  onSelect: () => void
  buttonRef?: (node: HTMLButtonElement | null) => void
  onHoverChange?: (hovered: boolean) => void
}) {
  const rail = mode === "rail"
  return (
    <button
      ref={buttonRef}
      type="button"
      aria-current={active ? "page" : undefined}
      aria-label={ariaLabel ?? label}
      className={cn(
        "flex items-center text-left text-sm transition-colors",
        rail ? "size-10 justify-center rounded-md p-0" : "gap-2 rounded-md px-3 py-2",
        active
          ? "bg-muted font-medium text-foreground"
          : "text-muted-foreground hover:bg-muted/60 hover:text-foreground",
      )}
      onClick={onSelect}
      onMouseEnter={() => onHoverChange?.(true)}
      onMouseLeave={() => onHoverChange?.(false)}
      onFocus={() => onHoverChange?.(true)}
      onBlur={() => onHoverChange?.(false)}
    >
      <Icon aria-hidden="true" className="size-4 shrink-0" />
      {!rail && label ? <span className="min-w-0 truncate">{label}</span> : null}
    </button>
  )
}

function SidebarGroupLabel({ children, className }: { children: string; className?: string }) {
  return (
    <div
      className={cn("px-3 pb-0.5 pt-3 text-[11px] font-medium text-muted-foreground/70", className)}
    >
      {children}
    </div>
  )
}

function isItemActive(view: AppView, viewName: AppView["name"]): boolean {
  if (view.name === "instance") {
    if (view.origin?.kind === "scope") return viewName === "scope"
    return viewName === "services"
  }
  return (
    view.name === viewName ||
    (view.name === "tool" && viewName === "tools") ||
    (view.name === "resource" && viewName === "resources") ||
    (view.name === "prompt" && viewName === "prompts") ||
    (view.name === "traceSession" && viewName === "traces")
  )
}

type FluidTip = {
  label: string
  top: number
  height: number
}

function FluidTooltip({ tip, visible }: { tip: FluidTip | null; visible: boolean }) {
  const measureRef = useRef<HTMLSpanElement>(null)
  const [width, setWidth] = useState(0)

  useLayoutEffect(() => {
    if (!tip || !measureRef.current) return
    setWidth(Math.ceil(measureRef.current.getBoundingClientRect().width) + 28)
  }, [tip?.label])

  if (!tip) return null

  const style: CSSProperties = {
    top: tip.top + tip.height / 2,
    width: Math.max(width, 48),
    height: tip.height,
    opacity: visible ? 1 : 0,
    transform: `translateY(-50%) translateX(${visible ? 0 : -4}px)`,
  }

  return (
    <div
      aria-hidden="true"
      className="pointer-events-none absolute left-[calc(100%+6px)] z-50 overflow-hidden rounded-full bg-foreground text-background shadow-md transition-[top,width,opacity,transform] duration-300 ease-[cubic-bezier(0.22,1,0.36,1)]"
      style={style}
    >
      <span
        ref={measureRef}
        className="absolute left-3.5 top-1/2 -translate-y-1/2 whitespace-nowrap text-sm font-medium"
      >
        {tip.label}
      </span>
    </div>
  )
}

function ElasticResizeHandle({
  handleProps,
}: {
  handleProps: ReturnType<typeof useElasticSidebarWidth>["handleProps"]
}) {
  return (
    <div
      {...handleProps}
      role="separator"
      aria-label="Resize sidebar"
      className="absolute inset-y-0 right-0 z-20 w-3 translate-x-1/2 cursor-ew-resize touch-none outline-none [-webkit-tap-highlight-color:transparent]"
    >
      <span className="sr-only" aria-live="polite">
        {Math.round(handleProps["aria-valuenow"])}px
      </span>
    </div>
  )
}

export function AppSidebar({
  onViewChange,
  view,
}: {
  onViewChange: (view: AppView) => void
  view: AppView
}) {
  const { t } = useI18n()
  const { snapshot, setDetailsOpen } = useDesktopUpdate()
  const sections = useNavSections()
  const itemRefs = useRef(new Map<string, HTMLButtonElement>())
  const [fluidTip, setFluidTip] = useState<FluidTip | null>(null)
  const [tipVisible, setTipVisible] = useState(false)

  const { displayWidth, interacting, asideRef, handleProps } = useElasticSidebarWidth()
  const width = displayWidth
  const mode = modeForWidth(width)
  const rail = mode === "rail"
  const showLabel = !rail && width >= SIDEBAR_LABEL_MIN_PX
  const updateLabel =
    snapshot && shouldShowSidebarUpdate(snapshot) ? updateStatusText(snapshot, t) : null
  const UpdateIcon =
    snapshot?.phase === "failed" || snapshot?.error === "incomplete"
      ? CircleAlertIcon
      : snapshot?.phase === "available"
        ? DownloadIcon
        : RotateCwIcon

  useEffect(() => {
    if (!rail) {
      setTipVisible(false)
      setFluidTip(null)
    }
  }, [rail])

  const showTipFor = (key: string, label: string, hovered: boolean) => {
    if (!rail) return
    if (!hovered) {
      setTipVisible(false)
      return
    }
    const button = itemRefs.current.get(key)
    const aside = asideRef.current
    if (!button || !aside) return
    const asideRect = aside.getBoundingClientRect()
    const buttonRect = button.getBoundingClientRect()
    setFluidTip({
      label,
      top: buttonRect.top - asideRect.top,
      height: buttonRect.height,
    })
    setTipVisible(true)
  }

  return (
    <aside
      ref={asideRef}
      className={cn(
        "relative flex shrink-0 flex-col border-r bg-card/40",
        !interacting && "transition-[width] duration-200 ease-out",
      )}
      style={{ width }}
    >
      <nav
        className={cn(
          "flex min-h-0 flex-1 flex-col gap-0.5 overflow-y-auto [scrollbar-width:none] [-ms-overflow-style:none] [&::-webkit-scrollbar]:hidden",
          rail ? "items-center p-1.5 pt-2" : "p-2 pt-3",
        )}
      >
        {sections.map((section, index) => (
          <div
            key={index}
            className={cn("flex flex-col gap-0.5 pb-1", rail && "items-center pb-1.5")}
          >
            {!rail && section.labelKey ? (
              <SidebarGroupLabel className={index === 0 ? "pt-0" : undefined}>
                {t(section.labelKey)}
              </SidebarGroupLabel>
            ) : rail && index > 0 ? (
              <div className="my-1 h-px w-6 bg-border/60" aria-hidden="true" />
            ) : null}
            {section.items.map((item) => {
              const key = item.view.name
              return (
                <SidebarItem
                  key={key}
                  active={isItemActive(view, item.view.name)}
                  icon={item.icon}
                  label={item.label}
                  mode={mode}
                  onSelect={() => onViewChange(item.view)}
                  buttonRef={(node) => {
                    if (node) itemRefs.current.set(key, node)
                    else itemRefs.current.delete(key)
                  }}
                  onHoverChange={(hovered) => showTipFor(key, item.label, hovered)}
                />
              )
            })}
          </div>
        ))}
      </nav>
      <div className="flex shrink-0 flex-col border-t border-border/40">
        {updateLabel ? (
          <div className={cn("p-2", rail && "p-1.5")}>
            <SidebarItem
              active={false}
              ariaLabel={updateLabel}
              icon={UpdateIcon}
              label={updateLabel}
              mode={mode}
              onSelect={() => setDetailsOpen(true)}
              buttonRef={(node) => {
                if (node) itemRefs.current.set("desktop-update", node)
                else itemRefs.current.delete("desktop-update")
              }}
              onHoverChange={(hovered) => showTipFor("desktop-update", updateLabel, hovered)}
            />
          </div>
        ) : null}
        <div className="flex h-14 items-center justify-center overflow-hidden">
          <MarkIcon
            className={cn(
              "shrink-0 text-foreground",
              rail ? "size-5" : showLabel ? "size-6" : "size-7",
            )}
          />
        </div>
      </div>
      {rail ? <FluidTooltip tip={fluidTip} visible={tipVisible} /> : null}
      <ElasticResizeHandle handleProps={handleProps} />
    </aside>
  )
}
