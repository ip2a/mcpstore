"use client"

import type * as React from "react"

import { cn } from "@/lib/utils"

function AnimatedBinIcon({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="animated-bin-icon"
      className={cn("group/bin inline-flex flex-col items-center justify-center", className)}
      {...props}
    >
      <svg
        className="w-[17px] origin-right transition-transform duration-300 group-hover/bin:rotate-45"
        viewBox="0 0 39 7"
        fill="none"
        xmlns="http://www.w3.org/2000/svg"
      >
        <line y1="5" x2="39" y2="5" stroke="currentColor" strokeWidth="4" />
        <line x1="12" y1="1.5" x2="26.0357" y2="1.5" stroke="currentColor" strokeWidth="3" />
      </svg>
      <svg
        className="w-[15px]"
        viewBox="0 0 33 39"
        fill="none"
        xmlns="http://www.w3.org/2000/svg"
      >
        <path
          d="M0 0H33H0ZM37 35C37 39.4183 33.4183 43 29 43H4C-0.418278 43 -4 39.4183 -4 35H4H29H37ZM4 43C-0.418278 43 -4 39.4183 -4 35V0H4V35V43ZM37 0V35C37 39.4183 33.4183 43 29 43V35V0H37Z"
          fill="currentColor"
        />
        <path d="M12 6L12 29" stroke="currentColor" strokeWidth="4" />
        <path d="M21 6V29" stroke="currentColor" strokeWidth="4" />
      </svg>
    </div>
  )
}

export { AnimatedBinIcon }