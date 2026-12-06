import { create } from "zustand"

export type ColorMode = "light" | "dark"
export const paletteChoices = ["soft", "classic"] as const
type Palette = (typeof paletteChoices)[number]
type Palettes = Record<ColorMode, Palette>

const defaults: Palettes = { light: "soft", dark: "classic" }
const keys = { light: "mcpstore.palette.light", dark: "mcpstore.palette.dark" }

function readPalette(mode: ColorMode): Palette {
  try {
    const saved = localStorage.getItem(keys[mode])
    if (saved === "soft" || saved === "classic") return saved
  } catch {
    // The panel can still use local preferences in memory when storage is unavailable.
  }
  return defaults[mode]
}

export const useThemePalettes = create<Palettes>(() => ({
  light: readPalette("light"),
  dark: readPalette("dark"),
}))

export function setPalette(mode: ColorMode, palette: Palette) {
  useThemePalettes.setState({ [mode]: palette })
  try {
    localStorage.setItem(keys[mode], palette)
  } catch {
    // Keep the selection for this session.
  }
}

export function initializeThemePalettes() {
  function apply({ light, dark }: Palettes) {
    document.documentElement.dataset.lightPalette = light
    document.documentElement.dataset.darkPalette = dark
  }
  apply(useThemePalettes.getState())
  useThemePalettes.subscribe(apply)
  window.addEventListener("storage", (event) => {
    if (event.storageArea !== window.localStorage) return
    if (event.key === null || event.key === keys.light || event.key === keys.dark) {
      useThemePalettes.setState({ light: readPalette("light"), dark: readPalette("dark") })
    }
  })
}
