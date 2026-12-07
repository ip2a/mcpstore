const STORAGE_KEY = "mcpstore.clients.workspace"

/** Last project directory chosen on the Clients / Agents page. */
export function readClientsWorkspace(): string | undefined {
  try {
    const raw = localStorage.getItem(STORAGE_KEY)?.trim()
    return raw || undefined
  } catch {
    return undefined
  }
}

export function writeClientsWorkspace(path: string): void {
  try {
    const trimmed = path.trim()
    if (!trimmed) {
      localStorage.removeItem(STORAGE_KEY)
      return
    }
    localStorage.setItem(STORAGE_KEY, trimmed)
  } catch {
    /* ignore quota / private mode */
  }
}
