/**
 * Golden-ratio dialog geometry — the single size spec for overlay sheets.
 *
 * Height is the control; width follows φ (1.618). A sheet keeps one proportion
 * at every window size instead of stretching with the viewport. The height cap
 * is what stops growth on large windows: extra room becomes margin around the
 * sheet, never a fatter dialog.
 *
 * Two-column detail sheets split at 560px of dialog width, with the identity
 * rail pinned to 28% so switching tabs never moves the column boundary.
 */

/** Detail / settings / filter sheets: ~748×462 at the 1048×720 default window, max ~803×496. */
export const DIALOG_SIZE =
  "@container flex max-h-none max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none [--dialog-h:min(64dvh,496px)] h-[var(--dialog-h)] w-[min(90vw,calc(var(--dialog-h)*1.618))]"

/** Full-form sheets (add/edit service): same ratio, taller budget for field groups. */
export const DIALOG_FORM_SIZE =
  "@container flex max-h-none max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none [--dialog-h:min(78dvh,604px)] h-[var(--dialog-h)] w-[min(90vw,calc(var(--dialog-h)*1.618))]"

/** Read-only content sheets (config file, JSON, tool detail): same ratio, tallest budget. */
export const DIALOG_CONTENT_SIZE =
  "@container flex max-w-none flex-col gap-0 overflow-hidden p-0 sm:max-w-none [--dialog-h:min(80dvh,640px)] h-[var(--dialog-h)] w-[min(90vw,calc(var(--dialog-h)*1.618))]"

/**
 * Compact slot — short prompts and single-field editors.
 * Height is content-driven here: padding a one-sentence dialog out to φ would be
 * empty space, not proportion. The slot stays fixed so these never grow either.
 */
export const DIALOG_COMPACT_SIZE = "sm:max-w-md"

/** Compact-but-multi-field (host/port, textarea + hints): still fixed, one step wider. */
export const DIALOG_COMPACT_WIDE_SIZE =
  "max-h-[min(85dvh,36rem)] overflow-y-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden sm:max-w-lg"

/** Filter sheets: fields left, sort/prefs right — equal halves, no identity rail. */
export const DIALOG_FILTER_GRID =
  "grid min-h-0 flex-1 grid-cols-1 grid-rows-[minmax(0,1fr)_auto] gap-4 overflow-hidden px-4 py-4 @min-[560px]:grid-cols-2 @min-[560px]:grid-rows-1 @min-[560px]:gap-5 @min-[560px]:px-5"

/** Body grid for identity-rail sheets: single column, then rail 28% + fluid aside. */
export const DIALOG_DETAIL_GRID =
  "grid min-h-0 flex-1 grid-cols-1 gap-4 overflow-hidden px-4 pb-4 pt-0 @min-[560px]:grid-cols-[28%_minmax(0,1fr)] @min-[560px]:gap-5 @min-[560px]:px-5 @min-[560px]:pb-4"

/** Left identity rail — same box in every tab, so the layout cannot drift. */
export const DIALOG_DETAIL_RAIL = "hidden min-h-0 min-w-0 pt-4 @min-[560px]:flex"

/** Right pane — scrolls on its own and owns the full body height in both layouts. */
export const DIALOG_DETAIL_ASIDE =
  "flex h-full min-h-0 min-w-0 w-full flex-col overflow-hidden pt-2"
