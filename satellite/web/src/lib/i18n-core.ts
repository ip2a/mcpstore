import type { UiLanguage } from "@/lib/api"
import { dictionaries, type I18nKey, type ResolvedLanguage } from "@/generated/i18n-dictionaries"

export type { I18nKey, ResolvedLanguage }
export { dictionaries }

export function browserLanguage(): ResolvedLanguage {
  if (typeof navigator !== "undefined" && navigator.language.toLowerCase().startsWith("zh"))
    return "zh"
  return "en"
}

export function resolveLanguage(language: UiLanguage | undefined): ResolvedLanguage {
  if (language === "zh" || language === "en") return language
  return browserLanguage()
}

type MessageValues = Record<string, string | number | null | undefined>

/** Interpolate the template once; inserted values are never interpreted as placeholders. */
export function formatMessageParts<T>(
  template: string,
  values: MessageValues,
  render: (slot: string, text: string, offset: number) => T,
): (string | T)[] {
  const parts: (string | T)[] = []
  let end = 0
  for (const match of template.matchAll(/\{(\w+)\}/g)) {
    const [token, slot] = match
    parts.push(template.slice(end, match.index))
    parts.push(
      Object.hasOwn(values, slot) ? render(slot, String(values[slot] ?? ""), match.index) : token,
    )
    end = match.index + token.length
  }
  parts.push(template.slice(end))
  return parts
}

export function translate(
  language: ResolvedLanguage,
  key: string,
  vars?: Record<string, string | number | null | undefined>,
) {
  const text: string =
    dictionaries[language][key as I18nKey] || dictionaries.en[key as I18nKey] || key
  return vars ? formatMessageParts(text, vars, (_, value) => value).join("") : text
}
