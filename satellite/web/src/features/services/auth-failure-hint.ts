import { isRecord } from "@/features/services/service-config-draft"
import type { ServiceInstance } from "@/lib/api"

/** Failure classes whose next step is the auth panel: a rejected token
 * request, an unusable keyring, a provider outage, a missing scope, or a
 * grant the authorization server does not support (reported as an invalid
 * config). */
const AUTH_FAILURE_CODES = new Set([
  "connection_auth_required",
  "connection_scope",
  "auth_failed",
  "oauth_provider_failed",
  "secure_storage_unavailable",
])

/** Whether the last connection failure is an authentication matter, so the
 * auth panel is shown with its guidance and actions. */
export function isAuthFailure(
  service: Pick<ServiceInstance, "state" | "effective_config">,
): boolean {
  const failure = service.state?.failure
  if (!failure) return false
  return (
    AUTH_FAILURE_CODES.has(failure.code) ||
    (failure.code === "config_invalid" && isRecord(service.effective_config?.auth))
  )
}

/** Fixed-shape authentication errors and the i18n key of their next step.
 * The backend keeps the class of the failure — the HTTP status and RFC 6749
 * §5.2 code of a token request, or one wording per error class — and drops
 * the provider's free text, so the message is all there is to go on.
 * `scripts/check-auth-plan.mjs` pins these patterns to the Rust messages. */
type AuthFailureHintKey =
  | "authFailureHintInvalidClient"
  | "authFailureHintInvalidGrant"
  | "authFailureHintInvalidScope"
  | "authFailureHintUnsupportedGrant"
  | "authFailureHintNoTokenEndpoint"
  | "authFailureHintMissingCredential"
  | "authFailureHintSecureStorage"
  | "authFailureHintRefreshFailed"
  | "authFailureHintProviderFailed"
  | "authFailureHintCallbackRejected"
  | "authFailureHintStartFailed"
  | "authFailureHintStoredDataInvalid"

const MESSAGE_HINTS: [pattern: RegExp, key: AuthFailureHintKey][] = [
  [
    /token request failed: HTTP \d{3} (invalid_client|unauthorized_client)\b/,
    "authFailureHintInvalidClient",
  ],
  [/token request failed: HTTP \d{3} invalid_grant\b/, "authFailureHintInvalidGrant"],
  [/token request failed: HTTP \d{3} invalid_scope\b/, "authFailureHintInvalidScope"],
  [/token request failed: HTTP \d{3} unsupported_grant_type\b/, "authFailureHintUnsupportedGrant"],
  [/token request failed: HTTP 404\b/, "authFailureHintNoTokenEndpoint"],
  [/client credentials are not available in secure storage/, "authFailureHintMissingCredential"],
  [/secure credential storage is unavailable/, "authFailureHintSecureStorage"],
  [/token refresh failed/, "authFailureHintRefreshFailed"],
  [/authentication provider operation failed/, "authFailureHintProviderFailed"],
  [/authorization callback was rejected/, "authFailureHintCallbackRejected"],
  [/authorization cannot start/, "authFailureHintStartFailed"],
  [/stored authentication data is invalid/, "authFailureHintStoredDataInvalid"],
]

/** The i18n key of the next step for an authentication failure message, or
 * `null` when the message already says what to fix. */
export function authFailureHintKey(message: string): AuthFailureHintKey | null {
  for (const [pattern, key] of MESSAGE_HINTS) {
    if (pattern.test(message)) return key
  }
  return null
}
