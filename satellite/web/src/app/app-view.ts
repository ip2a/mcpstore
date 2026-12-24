import type { ComponentType, SVGProps } from "react"
import {
  ActivityIcon,
  TentIcon,
  IdCardIcon,
  SquareLibraryIcon,
  ScrollTextIcon,
  SettingsIcon,
  ShipIcon,
  StickyNotesIcon,
  TreePalmIcon,
  WrenchIcon,
} from "lucide-react"
import type { ServiceAddress } from "@/lib/api"
import type { I18nKey } from "@/lib/i18n-core"
import { useI18n } from "@/lib/i18n-context"
import { McpServiceIcon } from "@/components/shared/default-service-icon"

/** Where the instance detail was opened from — drives breadcrumb root, not the page body. */
export type InstanceOrigin = { kind: "services" } | { kind: "scope"; scopeId: string }

export type AppView =
  | { name: "home" }
  | { name: "services"; cardInstanceId?: string; cardTab?: "sessions" }
  | { name: "scope"; scopeId?: string }
  | { name: "clients"; clientId?: string; entryName?: string; workspace?: string }
  | { name: "plugins"; tab?: "services" | "agents" }
  | { name: "tools"; instanceId?: string }
  | { name: "tool"; instanceId: string; toolName: string }
  | { name: "resources" }
  | { name: "resource"; instanceId: string; resourceUri: string }
  | { name: "prompts" }
  | { name: "prompt"; instanceId: string; promptName: string }
  | { name: "gateway" }
  | { name: "mcpfsScope"; scopeId: string }
  | {
      name: "traces"
      tab?:
        | "sessions"
        | "inbound"
        | "outbound"
        | "table"
        | "history"
        | "kv"
        | "calls"
        | "projection"
      /** Pre-applied request-history filter (deep link from the service usage pane). */
      historyFilter?: { service?: string; tool?: string; success?: boolean }
    }
  | { name: "traceSession"; sessionId: string; face: "gateway" | "upstream" }
  | { name: "settings" }
  | { name: "instance"; addr: ServiceAddress; origin?: InstanceOrigin }

export type NavViewName = Exclude<
  AppView["name"],
  "instance" | "tool" | "resource" | "prompt" | "traceSession" | "mcpfsScope"
>
export type NavGroupKey = "work" | "extensions" | "primitives" | "observability" | "config"

type NavIcon = ComponentType<SVGProps<SVGSVGElement>>

type NavEntry = { view: NavViewName; labelKey: I18nKey; icon: NavIcon; group: NavGroupKey }

/** Single source of truth for the sidebar: display order, grouping, labels, icons. */
const NAV_ENTRIES: NavEntry[] = [
  { view: "home", labelKey: "navHome", icon: TentIcon, group: "work" },
  { view: "services", labelKey: "navServices", icon: McpServiceIcon, group: "work" },
  { view: "scope", labelKey: "navAgents", icon: SquareLibraryIcon, group: "work" },
  { view: "clients", labelKey: "navClients", icon: IdCardIcon, group: "work" },
  { view: "gateway", labelKey: "gateway", icon: ShipIcon, group: "work" },
  { view: "plugins", labelKey: "navPlugins", icon: TreePalmIcon, group: "extensions" },
  { view: "tools", labelKey: "navTools", icon: WrenchIcon, group: "primitives" },
  { view: "resources", labelKey: "navResources", icon: StickyNotesIcon, group: "primitives" },
  { view: "prompts", labelKey: "navPrompts", icon: ScrollTextIcon, group: "primitives" },
  { view: "traces", labelKey: "navTraces", icon: ActivityIcon, group: "observability" },
  { view: "settings", labelKey: "settings", icon: SettingsIcon, group: "config" },
]

const NAV_GROUP_ORDER: { key: NavGroupKey; labelKey: I18nKey | null }[] = [
  { key: "work", labelKey: null },
  { key: "primitives", labelKey: "navGroupPrimitives" },
  { key: "observability", labelKey: "navGroupObservability" },
  { key: "extensions", labelKey: "navGroupExtensions" },
  { key: "config", labelKey: "navGroupConfig" },
]

export type NavItem = {
  view: Exclude<AppView, { name: "instance" }>
  label: string
  icon: NavIcon
}

export type NavSection = { labelKey: I18nKey | null; items: NavItem[] }

function navItem(t: (key: I18nKey) => string, { labelKey, icon, view }: NavEntry): NavItem {
  return { view: { name: view }, label: t(labelKey), icon }
}

export function useNavItems(): NavItem[] {
  const { t } = useI18n()
  return NAV_ENTRIES.map((entry) => navItem(t, entry))
}

export function useNavSections(): NavSection[] {
  const { t } = useI18n()
  return NAV_GROUP_ORDER.map(({ key, labelKey }) => ({
    labelKey,
    items: NAV_ENTRIES.filter((entry) => entry.group === key).map((entry) => navItem(t, entry)),
  }))
}

export function useViewTitle(view: AppView): string {
  const { t } = useI18n()
  if (view.name === "instance") return view.addr.service_name
  if (view.name === "tool") return view.toolName
  if (view.name === "resource") return view.resourceUri
  if (view.name === "prompt") return view.promptName
  if (view.name === "traceSession") return view.sessionId
  const entry = NAV_ENTRIES.find((item) => item.view === view.name)
  return entry ? t(entry.labelKey) : t("navServices")
}
