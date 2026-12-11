import type { ReactNode } from "react"
import { Checkbox } from "@/components/ui/checkbox"
import { cn } from "@/lib/utils"

/**
 * Checkbox choice with the hand-drawn tick animation (uiverse checkbox):
 * an SVG square plus a stroke-dashoffset draw-in check. The native checkbox
 * is visually hidden but keeps keyboard and a11y behavior.
 */
export function SketchCheckbox({
  checked,
  children,
  className,
  onCheckedChange,
}: {
  checked: boolean
  children?: ReactNode
  className?: string
  onCheckedChange: (checked: boolean) => void
}) {
  return (
    // The hidden Radix checkbox is a child of this label; the rule just cannot see it.
    // biome-ignore lint/a11y/noLabelWithoutControl: label wraps a visually-hidden Radix checkbox
    <label
      className={cn(
        "group flex min-h-9 min-w-0 cursor-pointer items-center gap-2 rounded-md px-1.5 py-2 text-sm hover:bg-muted/60",
        className,
      )}
    >
      <Checkbox
        className="peer sr-only"
        checked={checked}
        onCheckedChange={(value) => onCheckedChange(value === true)}
      />
      <svg
        viewBox="0 0 95 95"
        className="size-6 shrink-0 overflow-visible rounded-[4px] peer-focus-visible:outline-none peer-focus-visible:ring-[3px] peer-focus-visible:ring-ring/50"
      >
        <title hidden>{checked ? "✓" : ""}</title>
        <rect
          x={30}
          y={20}
          width={50}
          height={50}
          strokeWidth={6}
          className="fill-none stroke-foreground/50"
        />
        <g transform="translate(0,-952.36222)">
          <path
            d="m 56,963 c -102,122 6,9 7,9 17,-5 -66,69 -38,52 122,-77 -7,14 18,4 29,-11 45,-43 23,-4"
            strokeWidth={5}
            fill="none"
            className="stroke-foreground opacity-0 [stroke-dasharray:400] [stroke-dashoffset:400] transition-[stroke-dashoffset,opacity] duration-150 group-has-[[data-state=checked]]:opacity-100 group-has-[[data-state=checked]]:[stroke-dashoffset:0]"
          />
        </g>
      </svg>
      {children}
    </label>
  )
}

/** Multi-choice option rendered as a SketchCheckbox plus a label. */
export function SketchCheckboxOption({
  checked,
  label,
  onCheckedChange,
}: {
  checked: boolean
  label: string
  onCheckedChange: (checked: boolean) => void
}) {
  return (
    <SketchCheckbox checked={checked} onCheckedChange={onCheckedChange}>
      <span className="truncate" title={label}>
        {label}
      </span>
    </SketchCheckbox>
  )
}
