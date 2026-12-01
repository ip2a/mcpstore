import { invoke } from "@tauri-apps/api/core"

import { isDesktopShell } from "@/features/settings/updater"

// How the authorization URL reaches the user's browser:
// - Desktop shell (Tauri): the system default browser via the opener plugin.
//   A URL in a Tauri webview popup would share the app's webview process and
//   third-party cookie/redirect behavior differs per platform; the system
//   browser is the reliable handoff.
// - Web shell: a new tab/popup. The window is pre-opened synchronously inside
//   the click handler (popup blockers only allow windows opened during a user
//   gesture) and immediately given visible placeholder content, so the user
//   never stares at a blank window while the backend call is in flight.

export type AuthHandoffWindow = {
  navigate: (url: string) => void
  close: () => void
}

export function openAuthHandoffWindow(placeholderText: string): AuthHandoffWindow | null {
  const popup = window.open("about:blank", "_blank")
  if (!popup) return null
  popup.opener = null

  // Replace the blank document with a minimal "preparing sign-in" notice.
  // DOM APIs only (no innerHTML) so the text is never parsed as markup.
  const doc = popup.document
  doc.title = placeholderText
  doc.body.style.margin = "0"
  doc.body.style.display = "grid"
  doc.body.style.placeItems = "center"
  doc.body.style.minHeight = "100vh"
  doc.body.style.fontFamily = "system-ui, sans-serif"
  doc.body.style.color = "#555"
  const notice = doc.createElement("p")
  notice.textContent = placeholderText
  doc.body.appendChild(notice)

  return {
    navigate: (url) => popup.location.replace(url),
    close: () => popup.close(),
  }
}

/** Opens the URL in the system browser (desktop) or a new tab (web). Returns false when blocked or the opener failed. */
export async function openAuthUrlInBrowser(url: string): Promise<boolean> {
  if (isDesktopShell) {
    try {
      await invoke("plugin:opener|open_url", { url })
      return true
    } catch {
      return false
    }
  }
  // With noopener the browser may return null even when it opened the tab.
  const popup = window.open("about:blank", "_blank")
  if (!popup) return false
  popup.opener = null
  popup.location.replace(url)
  return true
}
