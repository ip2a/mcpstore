import type { ClientMcpItem } from "@/lib/api"

export function sourceLabel(item: ClientMcpItem, t: (key: string) => string) {
  const scopeKey = {
    user: "clientMcpUser",
    project_local: "clientMcpPrivate",
    project_shared: "clientMcpProject",
  }[item.scope]
  return [
    t(scopeKey),
    item.project,
    item.path,
    item.readers.length > 1 ? item.readers.join(" / ") : null,
  ]
    .filter(Boolean)
    .join(" · ")
}
