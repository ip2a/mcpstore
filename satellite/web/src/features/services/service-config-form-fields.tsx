import { FieldCollapsible } from "@/components/shared/field-collapsible"
import { KeyValuePairsEditor } from "@/components/shared/key-value-pairs-editor"
import { StringListEditor } from "@/components/shared/string-list-editor"
import { Field, FieldLabel } from "@/components/ui/field"
import { Input } from "@/components/ui/input"
import { InputGroup, InputGroupAddon, InputGroupInput } from "@/components/ui/input-group"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs"
import { Switch } from "@/components/ui/switch"
import { useI18n } from "@/lib/i18n-context"
import {
  getAuthPlan,
  getUiTransportMode,
  OAUTH_CLIENT_AUTH_METHODS,
  type OAuthClientAuthMethod,
  type OAuthRegistrationStrategy,
  type AuthMethodSelection,
  type ServiceConfigFields,
} from "@/features/services/service-config-draft"
import { AlertCircleIcon, ShieldCheckIcon, TriangleAlertIcon } from "lucide-react"
import { cn } from "@/lib/utils"

const AUTH_METHOD_OPTIONS: AuthMethodSelection[] = [
  "auto",
  "none",
  "bearer",
  "oauth",
  "client_credentials",
  "jwt_bearer",
]

/** Transitions that move the Authorization header between the generic headers
 * editor and the dedicated bearer field keep a single source of truth: the
 * bearer method owns the header, every other method hands it back. */
function switchAuthMethod(
  fields: ServiceConfigFields,
  method: AuthMethodSelection,
): Partial<ServiceConfigFields> {
  if (method === fields.authMethod) return {}
  if (method === "bearer" && fields.authMethod !== "bearer") {
    // Pull an existing Authorization header into the bearer field so it is
    // edited in one place and "clear token" removes it.
    const headerMatch = fields.headersText
      .split("\n")
      .map((line) => line.trim())
      .find((line) => /^authorization\s*=/i.test(line))
    if (!headerMatch) return { authMethod: method }
    const rawValue = headerMatch.slice(headerMatch.indexOf("=") + 1)
    const token = rawValue.trim().replace(/^Bearer\s+/i, "")
    const remaining = fields.headersText
      .split("\n")
      .filter((line) => line.trim() && !/^authorization\s*=/i.test(line.trim()))
      .join("\n")
    return { authMethod: method, bearerToken: token, headersText: remaining }
  }
  if (method !== "bearer" && fields.authMethod === "bearer") {
    // Hand the header back to the generic editor so switching methods never
    // silently drops a configured token.
    const token = fields.bearerToken.trim()
    const restored = token
      ? fields.headersText
          .split("\n")
          .filter((line) => line.trim())
          .concat([`Authorization=Bearer ${token}`])
          .join("\n")
      : fields.headersText
    return { authMethod: method, bearerToken: "", headersText: restored }
  }
  return { authMethod: method }
}

export function ServiceConfigFormFields({
  className,
  fields,
  onFieldsChange,
  showOauth = true,
}: {
  className?: string
  fields: ServiceConfigFields
  onFieldsChange: (fields: ServiceConfigFields) => void
  showOauth?: boolean
}) {
  const { t } = useI18n()
  const connectionMode = getUiTransportMode(fields.transport)
  const isStdio = connectionMode === "stdio"

  function updateFields(partial: Partial<ServiceConfigFields>) {
    onFieldsChange({ ...fields, ...partial })
  }

  return (
    <div className={cn("flex flex-col gap-4", className)}>
      {isStdio ? (
        <>
          <Field>
            <FieldLabel htmlFor="config-command">{t("command")}</FieldLabel>
            <Input
              id="config-command"
              value={fields.command}
              placeholder="npx"
              required
              onChange={(event) => updateFields({ command: event.target.value })}
            />
          </Field>

          <Field>
            <FieldLabel>{t("args")}</FieldLabel>
            <StringListEditor
              idPrefix="config-args"
              defaultEmptyRow
              value={fields.argsText}
              placeholder="-y"
              onChange={(argsText) => updateFields({ argsText })}
            />
          </Field>

          <FieldCollapsible title={t("envVars")} defaultOpen>
            <KeyValuePairsEditor
              idPrefix="config-env"
              defaultEmptyRow
              value={fields.envText}
              keyPlaceholder="TOKEN"
              valuePlaceholder="..."
              onChange={(envText) => updateFields({ envText })}
            />
          </FieldCollapsible>

          <FieldCollapsible title={t("workingDirectory")}>
            <InputGroup>
              <InputGroupAddon align="inline-start">cwd</InputGroupAddon>
              <InputGroupInput
                id="config-workingDir"
                value={fields.workingDir}
                placeholder={t("optional")}
                onChange={(event) => updateFields({ workingDir: event.target.value })}
              />
            </InputGroup>
          </FieldCollapsible>
        </>
      ) : (
        <>
          <Field>
            <FieldLabel htmlFor="config-url">{t("httpEndpoint")}</FieldLabel>
            <InputGroup>
              <InputGroupAddon align="inline-start">url</InputGroupAddon>
              <InputGroupInput
                id="config-url"
                value={fields.url}
                placeholder="https://example.com/mcp"
                required
                onChange={(event) => updateFields({ url: event.target.value })}
              />
            </InputGroup>
          </Field>

          <Field>
            <FieldLabel htmlFor="config-auth-method">{t("authMethodLabel")}</FieldLabel>
            <Select
              value={fields.authMethod}
              onValueChange={(value) =>
                updateFields(switchAuthMethod(fields, value as AuthMethodSelection))
              }
            >
              <SelectTrigger id="config-auth-method" className="w-full">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {AUTH_METHOD_OPTIONS.map((method) => (
                  <SelectItem key={method} value={method}>
                    {t(`authMethod_${method}`)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            <span className="text-xs text-muted-foreground">
              {t(`authMethodHint_${fields.authMethod}`)}
            </span>
          </Field>

          {fields.authMethod === "bearer" ? (
            <Field>
              <FieldLabel htmlFor="config-bearer-token">{t("bearerTokenLabel")}</FieldLabel>
              <InputGroup>
                <InputGroupAddon align="inline-start">Authorization</InputGroupAddon>
                <InputGroupInput
                  id="config-bearer-token"
                  type="password"
                  autoComplete="off"
                  value={fields.bearerToken}
                  placeholder={t("bearerTokenPlaceholder")}
                  onChange={(event) => updateFields({ bearerToken: event.target.value })}
                />
              </InputGroup>
              <span className="text-xs text-muted-foreground">{t("bearerTokenHint")}</span>
            </Field>
          ) : null}

          {fields.authMethod === "auto" && fields.resolvedGrant ? (
            <div className="rounded-md border p-3 text-sm">
              <p className="flex items-center gap-2 text-muted-foreground">
                <ShieldCheckIcon className="size-4 shrink-0" />
                {t("authResolvedGrantPresent")}
              </p>
            </div>
          ) : null}

          {fields.authMethod === "client_credentials" ? (
            <MachineCredentialsFields fields={fields} onFieldsChange={updateFields} />
          ) : null}

          {fields.authMethod === "jwt_bearer" ? (
            <JwtBearerFields fields={fields} onFieldsChange={updateFields} />
          ) : null}

          {showOauth && (fields.authMethod === "oauth" || fields.authMethod === "auto") ? (
            <FieldCollapsible
              title={t("authAdvancedSettings")}
              defaultOpen={fields.authMethod === "oauth"}
            >
              <OAuthAdvancedFields fields={fields} onFieldsChange={updateFields} />
            </FieldCollapsible>
          ) : null}

          <FieldCollapsible title={t("headers")} defaultOpen={false}>
            <KeyValuePairsEditor
              idPrefix="config-headers"
              defaultEmptyRow
              valueField="textarea"
              value={fields.headersText}
              keyPlaceholder="X-Custom-Header"
              valuePlaceholder="..."
              onChange={(headersText) => updateFields({ headersText })}
            />
          </FieldCollapsible>

          <AuthPlanPreview fields={fields} />
        </>
      )}
    </div>
  )
}

/** Registration strategy + identity + scopes override for the interactive
 * OAuth flow (also shown under Auto as login planning). */
function OAuthAdvancedFields({
  fields,
  onFieldsChange,
}: {
  fields: ServiceConfigFields
  onFieldsChange: (partial: Partial<ServiceConfigFields>) => void
}) {
  const { t } = useI18n()

  return (
    <div className="flex flex-col gap-3">
      {fields.authMethod === "auto" ? (
        <p className="text-xs text-muted-foreground">{t("authAdvancedAutoNote")}</p>
      ) : null}
      <Field>
        <FieldLabel htmlFor="config-oauth-strategy">{t("oauthStrategyLabel")}</FieldLabel>
        <Select
          value={fields.oauthStrategy}
          onValueChange={(value) =>
            onFieldsChange({ oauthStrategy: value as OAuthRegistrationStrategy })
          }
        >
          <SelectTrigger id="config-oauth-strategy" className="w-full">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="auto">{t("oauthStrategy_auto")}</SelectItem>
            <SelectItem value="prereg">{t("oauthStrategy_prereg")}</SelectItem>
            <SelectItem value="cimd">{t("oauthStrategy_cimd")}</SelectItem>
            <SelectItem value="dcr">{t("oauthStrategy_dcr")}</SelectItem>
          </SelectContent>
        </Select>
        <span className="text-xs text-muted-foreground">
          {t(`oauthStrategyHint_${fields.oauthStrategy}`)}
        </span>
      </Field>

      {fields.oauthStrategy === "prereg" || fields.oauthStrategy === "auto" ? (
        <Field>
          <FieldLabel htmlFor="config-oauth-client-id">{t("oauthClientId")}</FieldLabel>
          <Input
            id="config-oauth-client-id"
            value={fields.oauthClientId}
            placeholder="client-id-from-provider"
            required={fields.oauthStrategy === "prereg"}
            onChange={(event) => onFieldsChange({ oauthClientId: event.target.value })}
          />
        </Field>
      ) : null}

      {fields.oauthStrategy === "prereg" ? (
        <Field>
          <FieldLabel htmlFor="config-oauth-client-auth">
            {t("oauthClientAuthMethodLabel")}
          </FieldLabel>
          <Select
            value={fields.oauthClientAuthMethod}
            onValueChange={(value) =>
              onFieldsChange({ oauthClientAuthMethod: value as OAuthClientAuthMethod })
            }
          >
            <SelectTrigger id="config-oauth-client-auth" className="w-full">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {OAUTH_CLIENT_AUTH_METHODS.map((method) => (
                <SelectItem key={method} value={method}>
                  {t(`oauthClientAuthMethod_${method}`)}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </Field>
      ) : null}

      {fields.oauthStrategy === "prereg" ? (
        <Field>
          <FieldLabel htmlFor="config-oauth-client-secret">
            {t("oauthClientSecretLabel")}
          </FieldLabel>
          <Input
            id="config-oauth-client-secret"
            type="password"
            autoComplete="new-password"
            value={fields.oauthClientSecret}
            placeholder={
              fields.oauthClientAuthMethod === "none"
                ? t("oauthClientSecretPlaceholderPublic")
                : t("oauthClientSecretPlaceholderReplace")
            }
            onChange={(event) => onFieldsChange({ oauthClientSecret: event.target.value })}
          />
          <span className="text-xs text-muted-foreground">{t("oauthClientSecretHint")}</span>
        </Field>
      ) : null}

      {fields.oauthStrategy === "cimd" || fields.oauthStrategy === "auto" ? (
        <Field>
          <FieldLabel htmlFor="config-oauth-client-metadata-url">
            {t("oauthClientMetadataUrl")}
          </FieldLabel>
          <Input
            id="config-oauth-client-metadata-url"
            type="url"
            value={fields.oauthClientMetadataUrl}
            placeholder="https://client.example/mcpstore.json"
            onChange={(event) => onFieldsChange({ oauthClientMetadataUrl: event.target.value })}
          />
          <span className="text-xs text-muted-foreground">{t("oauthClientMetadataUrlHint")}</span>
        </Field>
      ) : null}

      <Field>
        <FieldLabel htmlFor="config-oauth-scopes">{t("oauthScopeOverrideLabel")}</FieldLabel>
        <Input
          id="config-oauth-scopes"
          value={fields.oauthScopes}
          placeholder="read:data write:data"
          onChange={(event) => onFieldsChange({ oauthScopes: event.target.value })}
        />
        <span className="text-xs text-muted-foreground">{t("oauthScopeOverrideHint")}</span>
      </Field>

      <Field
        orientation="horizontal"
        className="justify-between [&>[data-slot=field-label]]:flex-none"
      >
        <FieldLabel htmlFor="config-oauth-path-scoped">{t("oauthPathScopedIssuer")}</FieldLabel>
        <Switch
          id="config-oauth-path-scoped"
          checked={fields.oauthAdvanced.allow_path_scoped_issuer === true}
          onCheckedChange={(checked) => {
            const advanced = { ...fields.oauthAdvanced }
            if (checked) {
              advanced.allow_path_scoped_issuer = true
            } else {
              delete advanced.allow_path_scoped_issuer
            }
            onFieldsChange({ oauthAdvanced: advanced })
          }}
        />
      </Field>
      <span className="text-xs text-muted-foreground">{t("oauthPathScopedIssuerHint")}</span>
    </div>
  )
}

/** Machine-to-machine grant: client_id editable, the rest of the configured
 * grant (auth method, JWT algorithm, resource/audience) is preserved. The
 * secret or private key lives in the system keyring and is managed from the
 * service's authorization panel. */
function MachineCredentialsFields({
  fields,
  onFieldsChange,
}: {
  fields: ServiceConfigFields
  onFieldsChange: (partial: Partial<ServiceConfigFields>) => void
}) {
  const { t } = useI18n()

  return (
    <div className="flex flex-col gap-3">
      <Field>
        <FieldLabel htmlFor="config-machine-client-id">{t("oauthClientId")}</FieldLabel>
        <Input
          id="config-machine-client-id"
          value={fields.oauthClientId}
          placeholder="service-client-id"
          required
          onChange={(event) => onFieldsChange({ oauthClientId: event.target.value })}
        />
      </Field>
      <p className="text-xs text-muted-foreground">{t("machineCredentialsHint")}</p>
    </div>
  )
}

/** Cross-app access (XAA): the identity fields of the RFC 7523 jwt-bearer
 * grant. The signing key (and optional client secret) live in the system
 * keyring and are managed from the service's authorization panel; the rest
 * of the configured grant (issuer, audience, resource, email, algorithms)
 * round-trips untouched. */
function JwtBearerFields({
  fields,
  onFieldsChange,
}: {
  fields: ServiceConfigFields
  onFieldsChange: (partial: Partial<ServiceConfigFields>) => void
}) {
  const { t } = useI18n()

  return (
    <div className="flex flex-col gap-3">
      <Field>
        <FieldLabel htmlFor="config-jwt-bearer-client-id">{t("oauthClientId")}</FieldLabel>
        <Input
          id="config-jwt-bearer-client-id"
          value={fields.oauthClientId}
          placeholder="cross-app-client-id"
          required
          onChange={(event) => onFieldsChange({ oauthClientId: event.target.value })}
        />
      </Field>
      <Field>
        <FieldLabel htmlFor="config-jwt-bearer-subject">{t("jwtBearerSubject")}</FieldLabel>
        <Input
          id="config-jwt-bearer-subject"
          value={fields.oauthSubject}
          placeholder="user@example.com"
          required
          onChange={(event) => onFieldsChange({ oauthSubject: event.target.value })}
        />
        <span className="text-xs text-muted-foreground">{t("jwtBearerSubjectHint")}</span>
      </Field>
      <Field>
        <FieldLabel htmlFor="config-jwt-bearer-token-endpoint">
          {t("jwtBearerTokenEndpoint")}
        </FieldLabel>
        <Input
          id="config-jwt-bearer-token-endpoint"
          type="url"
          value={fields.oauthTokenEndpoint}
          placeholder="https://auth.example/token"
          required
          onChange={(event) => onFieldsChange({ oauthTokenEndpoint: event.target.value })}
        />
        <span className="text-xs text-muted-foreground">{t("jwtBearerTokenEndpointHint")}</span>
      </Field>
      <Field>
        <FieldLabel htmlFor="config-jwt-bearer-scopes">{t("oauthScopeOverrideLabel")}</FieldLabel>
        <Input
          id="config-jwt-bearer-scopes"
          value={fields.oauthScopes}
          placeholder="read:data write:data"
          onChange={(event) => onFieldsChange({ oauthScopes: event.target.value })}
        />
      </Field>
      <p className="text-xs text-muted-foreground">{t("jwtBearerHint")}</p>
    </div>
  )
}

/** Plan preview: at most the first blocker (destructive) + first warning
 * (amber), then the step list. Plans only — it never claims remote results. */
function AuthPlanPreview({ fields }: { fields: ServiceConfigFields }) {
  const { t } = useI18n()
  const { entries } = getAuthPlan(fields)
  const blocker = entries.find((entry) => entry.kind === "blocker")
  const warning = entries.find((entry) => entry.kind === "warning")
  const steps = entries.filter((entry) => entry.kind === "step")
  if (entries.length === 0) return null

  return (
    <div className="flex flex-col gap-1.5 rounded-md border bg-muted/30 p-3 text-xs">
      {blocker ? (
        <p className="flex items-start gap-2 font-medium text-destructive">
          <AlertCircleIcon className="mt-0.5 size-3.5 shrink-0" />
          {t(blocker.key, blocker.values)}
        </p>
      ) : null}
      {warning ? (
        <p className="flex items-start gap-2 text-amber-600 dark:text-amber-400">
          <TriangleAlertIcon className="mt-0.5 size-3.5 shrink-0" />
          {t(warning.key, warning.values)}
        </p>
      ) : null}
      <ol className="flex flex-col gap-1">
        {steps.map((step) => (
          <li key={step.key} className="flex items-start gap-2 text-muted-foreground">
            <span aria-hidden className="mt-[0.15rem] size-1 shrink-0 rounded-full bg-current" />
            {t(step.key, step.values)}
          </li>
        ))}
      </ol>
    </div>
  )
}
