import { toast } from "sonner"

import {
  keyringEdit,
  keyringValue,
  usesKeyring,
  type KeyringCredential,
  type KeyringEdit,
  type KeyringValueState,
  type ServiceConfigFields,
} from "@/features/services/service-config-draft"
import {
  clearServiceClientSecret,
  clearServicePrivateKey,
  saveServiceClientSecret,
  saveServicePrivateKey,
  type ScopeRef,
} from "@/lib/api"
import type { useI18n } from "@/lib/i18n-context"

type Translate = ReturnType<typeof useI18n>["t"]

type KeyringTarget = { serviceName: string; scope: ScopeRef }

/** The form state of the two keyring values: the typed replacement and the
 * queued removal of each. */
type KeyringFields = Pick<
  ServiceConfigFields,
  "oauthClientSecret" | "oauthClearClientSecret" | "oauthPrivateKey" | "oauthClearPrivateKey"
>

const WRITES: Record<
  KeyringCredential,
  {
    /** Copies a state that must stay pending back into the form. */
    keep: (pending: KeyringFields, state: KeyringValueState) => void
    save: (target: KeyringTarget, value: string) => Promise<unknown>
    remove: (target: KeyringTarget) => Promise<unknown>
    failed: string
  }
> = {
  secret: {
    keep: (pending, state) => {
      pending.oauthClientSecret = state.value
      pending.oauthClearClientSecret = state.clear
    },
    save: (target, value) => saveServiceClientSecret({ ...target, clientSecret: value }),
    remove: (target) => clearServiceClientSecret(target),
    failed: "keyringClientSecretWriteFailed",
  },
  privateKey: {
    keep: (pending, state) => {
      pending.oauthPrivateKey = state.value
      pending.oauthClearPrivateKey = state.clear
    },
    save: (target, value) => saveServicePrivateKey({ ...target, privateKeyPem: value }),
    remove: (target) => clearServicePrivateKey(target),
    failed: "keyringPrivateKeyWriteFailed",
  },
}

/** Applies the form's pending keyring edits once the service config is saved
 * (the keyring slot is keyed by the saved grant): a typed value replaces the
 * stored one, a queued removal deletes it. Only values the saved grant
 * authenticates with are written. Best-effort — the config save already
 * succeeded — so a failure is reported and the edit stays pending. Returns
 * the edits that are still pending. */
export async function persistKeyringEdits(
  target: KeyringTarget,
  fields: ServiceConfigFields,
  t: Translate,
): Promise<KeyringFields> {
  const used = usesKeyring(fields)
  const pending: KeyringFields = {
    oauthClientSecret: "",
    oauthClearClientSecret: false,
    oauthPrivateKey: "",
    oauthClearPrivateKey: false,
  }
  for (const credential of ["secret", "privateKey"] as const) {
    const write = WRITES[credential]
    const state = keyringValue(fields, credential)
    const edit: KeyringEdit = used[credential] ? keyringEdit(state) : "keep"
    if (edit === "keep") write.keep(pending, state)
    else {
      try {
        if (edit === "save") await write.save(target, state.value.trim())
        else await write.remove(target)
      } catch (error) {
        write.keep(pending, state)
        const reason = error instanceof Error ? `: ${error.message}` : ""
        toast.warning(`${t(write.failed)}${reason}`)
      }
    }
  }
  return pending
}
